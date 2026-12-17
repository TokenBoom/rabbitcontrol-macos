//! 多窗口创建与动态多会话窗口生命周期（设计文档 §8.3）。
//!
//! 主窗口由 `tauri.conf.json` 的 `app.windows[0]` 定义；本模块负责按需创建：
//! - 全局唯一 W1 设置窗口（`"settings"`）；
//! - 按会话 ID 绑定的动态远控桌面窗口（`"session-{sid}"`）及工具窗口
//!   （`"transfer-{sid}"` / `"terminal-{sid}"` / `"portmap-{sid}"`）。
//!
//! 同 label 窗口已存在时只聚焦、不重建；多路并发 S1 窗口采用 `(+28, +28)` 逻辑像素级联排布
//! 并钳制于当前显示器边界内（P2-1）。

pub(crate) mod labels;

use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, State, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};

use crate::main_app::emit_router;
use crate::state::AppState;
use labels::{
    open_session_windows, resolve_command_session_id, WindowLabel, SESSION_DEFAULT_H,
    SESSION_DEFAULT_W, SESSION_MIN_H, SESSION_MIN_W,
};

pub(crate) use labels::{
    close_all_child_windows, close_all_session_and_tool_windows as close_session_and_tool_windows,
    close_windows_for_session,
};

/// S1 会话窗口顶部工具条逻辑高度（与 `tokens.css` 的 `--session-bar-h: 48px` 一致）。
pub(crate) const SESSION_TOOLBAR_HEIGHT: f64 = 48.0;

/// 主窗口标准默认逻辑尺寸（匹配 `tauri.conf.json`）。
const MAIN_DEFAULT_W: f64 = 1000.0;
const MAIN_DEFAULT_H: f64 = 660.0;
/// 主窗口最小逻辑尺寸（匹配 `tauri.conf.json` 与 `main.css`）。
const MAIN_MIN_W: f64 = 820.0;
const MAIN_MIN_H: f64 = 540.0;
/// 2K/4K 大屏主窗口默认逻辑尺寸。
const MAIN_LARGE_W: f64 = 1120.0;
const MAIN_LARGE_H: f64 = 720.0;

/// 无法读取显示器尺寸时的逻辑分辨率兜底（14" MacBook Pro）。
const FALLBACK_MONITOR_W: f64 = 1512.0;
const FALLBACK_MONITOR_H: f64 = 982.0;

/// 多路并发 S1 窗口每级逻辑像素级联偏移（P2-1）。
const CASCADE_STEP_LOGICAL_PX: f64 = 28.0;
/// 级联偏移周期（最多 6 级后回绕，防止在多路反复开关后越界）。
const CASCADE_WRAP_STEPS: usize = 6;

/// 工具窗口种类（对应设计文档 §2 窗口清单的 W1–W4 与 S1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolWindow {
    /// W1 设置：660×640，不可调整大小（§2）。
    Settings,
    /// W2 文件传输：1400×860，最小 1120×720（§2）。
    Transfer,
    /// W3 终端：960×640，最小 680×460。
    Terminal,
    /// W4 端口映射：1280×780，最小 960×600（§2）。
    PortMap,
    /// S1 远控会话：默认 1160×760，最小 640×440，可全屏（§2）。
    Session,
}

impl ToolWindow {
    /// 从 IPC 传来的字符串解析窗口种类；未知值返回 `None`。
    fn parse(kind: &str) -> Option<Self> {
        match kind {
            "settings" => Some(Self::Settings),
            "transfer" => Some(Self::Transfer),
            "terminal" => Some(Self::Terminal),
            "portmap" => Some(Self::PortMap),
            "session" => Some(Self::Session),
            _ => None,
        }
    }

    /// 绑定 `sid` 构造强类型 [`WindowLabel`]（`Settings` 无需 `sid`）。
    fn into_label(self, sid: u64) -> WindowLabel {
        match self {
            Self::Settings => WindowLabel::Settings,
            Self::Transfer => WindowLabel::Transfer(sid),
            Self::Terminal => WindowLabel::Terminal(sid),
            Self::PortMap => WindowLabel::PortMap(sid),
            Self::Session => WindowLabel::Session(sid),
        }
    }
}

/// 计算级联窗口在显示器工作区内的安全逻辑左上角坐标（纯函数，便于单测）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_cascaded_window_origin(
    base_x: f64,
    base_y: f64,
    win_w: f64,
    win_h: f64,
    mon_x: f64,
    mon_y: f64,
    mon_w: f64,
    mon_h: f64,
    cascade_index: usize,
) -> (f64, f64) {
    let step = (cascade_index % CASCADE_WRAP_STEPS) as f64 * CASCADE_STEP_LOGICAL_PX;
    let max_x = (mon_x + mon_w - win_w).max(mon_x);
    let max_y = (mon_y + mon_h - win_h).max(mon_y);
    let x = (base_x + step).clamp(mon_x, max_x);
    let y = (base_y + step).clamp(mon_y, max_y);
    (x, y)
}

/// 读取窗口所在显示器的逻辑原点与逻辑尺寸（物理像素除以 `scale_factor`）。
fn monitor_logical_rect(win: &WebviewWindow) -> Option<(f64, f64, f64, f64)> {
    let monitor = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| win.primary_monitor().ok().flatten())?;
    let scale = monitor.scale_factor();
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let pos = monitor.position();
    let size = monitor.size();
    let x = f64::from(pos.x) / scale;
    let y = f64::from(pos.y) / scale;
    let w = f64::from(size.width) / scale;
    let h = f64::from(size.height) / scale;
    if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
        Some((x, y, w, h))
    } else {
        None
    }
}

/// 将窗口左上角位置按 `cascade_index` 偏移并钳制在显示器逻辑矩形内（P2-1）。
fn apply_cascade_or_clamp_position(win: &WebviewWindow, cascade_index: usize) {
    let Some((mon_x, mon_y, mon_w, mon_h)) = monitor_logical_rect(win) else {
        return;
    };
    let scale = win.scale_factor().unwrap_or(1.0);
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let Ok(pos) = win.outer_position() else {
        return;
    };
    let Ok(size) = win.outer_size() else {
        return;
    };
    let cur_x = f64::from(pos.x) / scale;
    let cur_y = f64::from(pos.y) / scale;
    let win_w = f64::from(size.width) / scale;
    let win_h = f64::from(size.height) / scale;
    let (nx, ny) = compute_cascaded_window_origin(
        cur_x,
        cur_y,
        win_w,
        win_h,
        mon_x,
        mon_y,
        mon_w,
        mon_h,
        cascade_index,
    );
    let _ = win.set_position(LogicalPosition::new(nx, ny));
}

/// 按强类型 [`WindowLabel`] 创建（或聚焦）窗口，返回 `Ok(true)` 表示新建、`Ok(false)` 表示复用聚焦。
fn show_window_by_label(
    app: &AppHandle,
    target: WindowLabel,
    url: &str,
    title: &str,
    cascade_index: usize,
) -> Result<bool, String> {
    let label_str = target.to_label_string();
    if let Some(existing) = app.get_webview_window(&label_str) {
        let _ = existing.unminimize();
        existing.show().map_err(|e| e.to_string())?;
        existing.set_focus().map_err(|e| e.to_string())?;
        return Ok(false);
    }

    let (width, height, min_width, min_height, resizable) = target.geometry();
    let mut builder = WebviewWindowBuilder::new(app, &label_str, WebviewUrl::App(url.into()))
        .title(title)
        .inner_size(width, height)
        .min_inner_size(min_width, min_height)
        .resizable(resizable)
        .center();

    if target.is_transparent() {
        builder = builder.transparent(true);
    }

    // macOS：工具窗口与主窗口同为 Overlay 标题栏 + 隐藏标题，
    // 让页面内自绘的标题栏与原生交通灯共存（与主窗口一致，见 tauri.conf.json）。
    #[cfg(target_os = "macos")]
    {
        builder = builder
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true);
    }

    let win = builder.build().map_err(|e| e.to_string())?;
    if cascade_index > 0 {
        apply_cascade_or_clamp_position(&win, cascade_index);
    }
    let _ = win.set_focus();
    Ok(true)
}

/// 读取指定 `sid` 会话的展示设备名（用于格式化窗口标题）。
fn session_device_name(state: &AppState, sid: u64) -> String {
    let Some(entry) = state.get_session_entry(sid) else {
        return String::new();
    };
    let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = st.active.as_ref() {
        return active.meta.device_name.clone();
    }
    if let Some((_, ref meta)) = st.last_session_params {
        return meta.device_name.clone();
    }
    String::new()
}

/// IPC 命令：打开工具窗口（W1 设置 或 绑定 `sessionId` 的 W2–W4 / S1）。
///
/// 门禁规则：除 `"settings"` 外，其余工具/会话窗口均要求 `gate == Authenticated`。
#[tauri::command]
pub async fn open_tool_window(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    kind: String,
    session_id: Option<u64>,
) -> Result<(), String> {
    state.require_unlocked()?;
    if kind.trim().eq_ignore_ascii_case("app-windows") {
        state.require_authenticated()?;
        let resolved_sid = resolve_command_session_id(&window, session_id).ok();
        crate::commands::show_and_focus_main_window(&app);
        let _ = app.emit_to(
            "main",
            "window-mode://open-picker-request",
            serde_json::json!({ "sessionId": resolved_sid }),
        );
        return Ok(());
    }
    let kind = ToolWindow::parse(&kind).ok_or_else(|| format!("未知窗口类型：{kind}"))?;
    if kind == ToolWindow::Settings {
        let wl = WindowLabel::Settings;
        let _ = show_window_by_label(&app, wl, &wl.url(false), &wl.format_title(""), 0)?;
        return Ok(());
    }

    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("目标远控会话不存在或已断开".to_string());
    };
    let device_name = {
        let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = st.active.as_ref().filter(|s| !s.disconnecting) {
            let perms = active.meta.tool_permissions;
            match kind {
                ToolWindow::Transfer if !perms.allow_file_transfer => {
                    return Err("被控端已禁止本次远程协助使用文件传输".to_string());
                }
                ToolWindow::Terminal if !perms.allow_terminal => {
                    return Err("远程终端仅限本人账号使用".to_string());
                }
                ToolWindow::PortMap if !perms.allow_port_map => {
                    return Err("端口映射仅限本人账号使用".to_string());
                }
                _ => {}
            }
            active.meta.device_name.clone()
        } else if let Some((_, ref meta)) = st.last_session_params {
            meta.device_name.clone()
        } else {
            String::new()
        }
    };

    if kind == ToolWindow::Session {
        return focus_session_window_for_sid(app, sid).await;
    }

    let wl = kind.into_label(sid);
    if kind == ToolWindow::PortMap && app.get_webview_window(&wl.to_label_string()).is_none() {
        entry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .portmap_window_ready = false;
    }
    let _ = show_window_by_label(&app, wl, &wl.url(false), &wl.format_title(&device_name), 0)?;
    Ok(())
}

/// 打开（或聚焦）指定 `sid` 的远控会话窗口（`session-{sid}`）：
/// - 若该槽位当前无活动会话，先清空残留的 `last_session_update` 快照，防新窗口拉到旧会话 `Ended`（U-H2）；
/// - `watch_only == true` 时通过 `?sid={sid}&watch=1` 启动只读观看态（U-M7）；
/// - 若已有其他打开的 S1 窗口，则自动按 `(+28, +28)` 逻辑像素级联错开（P2-1）。
pub(crate) fn ensure_session_window(
    app: &AppHandle,
    state: &AppState,
    sid: u64,
    watch_only: bool,
) -> Result<(), String> {
    if let Some(entry) = state.get_session_entry(sid) {
        let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.active.is_none() {
            st.last_session_update = None;
        }
    }
    let device_name = session_device_name(state, sid);
    let wl = WindowLabel::Session(sid);
    let cascade_index = open_session_windows(app)
        .iter()
        .filter(|(s, _)| *s != sid)
        .count();
    let _ = show_window_by_label(
        app,
        wl,
        &wl.url(watch_only),
        &wl.format_title(&device_name),
        cascade_index,
    )?;
    Ok(())
}

/// IPC 命令：打开指定 `sid` 的远控会话窗口（S1）。
#[tauri::command]
pub fn open_session_window(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: Option<u64>,
    watch_only: Option<bool>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let watch = watch_only.unwrap_or(false);
    ensure_session_window(&app, &state, sid, watch)?;
    if !watch {
        crate::commands::reconcile_session_window_clipboard_focus(&app, &state, sid);
    }
    Ok(())
}

/// 读取窗口所在显示器的逻辑尺寸（物理像素除以 `scale_factor`）。
fn monitor_logical_size(win: &WebviewWindow) -> Option<(f64, f64)> {
    monitor_logical_rect(win).map(|(_, _, w, h)| (w, h))
}

/// 读取窗口当前内部逻辑尺寸（物理像素除以 `scale_factor`）。
fn window_logical_inner_size(win: &WebviewWindow) -> Option<(f64, f64)> {
    let phys = win.inner_size().ok()?;
    let scale = win.scale_factor().unwrap_or(1.0);
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let w = f64::from(phys.width) / scale;
    let h = f64::from(phys.height) / scale;
    if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
        Some((w, h))
    } else {
        None
    }
}

/// 根据显示器逻辑分辨率计算主窗口启动最佳尺寸。
#[allow(dead_code)]
pub(crate) fn compute_optimal_main_window_size(monitor_w: f64, monitor_h: f64) -> (f64, f64) {
    if !monitor_w.is_finite() || !monitor_h.is_finite() || monitor_w <= 0.0 || monitor_h <= 0.0 {
        return (MAIN_DEFAULT_W, MAIN_DEFAULT_H);
    }

    let (target_w, target_h, ratio_w, ratio_h) = if monitor_w >= 2200.0 && monitor_h >= 1200.0 {
        (MAIN_LARGE_W, MAIN_LARGE_H, 0.78, 0.78)
    } else if monitor_w < 1440.0 || monitor_h < 840.0 {
        (MAIN_DEFAULT_W, MAIN_DEFAULT_H, 0.82, 0.80)
    } else {
        (MAIN_DEFAULT_W, MAIN_DEFAULT_H, 0.78, 0.78)
    };

    let cap_w = (monitor_w * ratio_w).floor().max(1.0);
    let cap_h = (monitor_h * ratio_h).floor().max(1.0);
    let scale = (cap_w / target_w).min(cap_h / target_h).min(1.0);

    let max_mon_w = if monitor_w >= 1.0 {
        monitor_w.floor()
    } else {
        monitor_w
    };
    let max_mon_h = if monitor_h >= 1.0 {
        monitor_h.floor()
    } else {
        monitor_h
    };

    let w = (target_w * scale)
        .round()
        .min(cap_w)
        .max(MAIN_MIN_W)
        .min(max_mon_w);
    let h = (target_h * scale)
        .round()
        .min(cap_h)
        .max(MAIN_MIN_H)
        .min(max_mon_h);
    (w, h)
}

/// 启动时按主窗口所在显示器逻辑分辨率自适应调整主窗口大小并居中。
#[allow(dead_code)]
pub(crate) fn adapt_main_window_on_startup(app: &AppHandle) {
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    let (monitor_w, monitor_h) =
        monitor_logical_size(&win).unwrap_or((FALLBACK_MONITOR_W, FALLBACK_MONITOR_H));
    let (w, h) = compute_optimal_main_window_size(monitor_w, monitor_h);
    let _ = win.set_size(LogicalSize::new(w, h));
    let _ = win.center();
}

/// 计算 S1 会话窗口贴合远端视频分辨率的零黑边逻辑尺寸。
#[allow(dead_code)]
pub(crate) fn compute_fit_session_window_size(
    video_w: u32,
    video_h: u32,
    monitor_w: f64,
    monitor_h: f64,
    current_size: Option<(f64, f64)>,
    toolbar_h: f64,
) -> (f64, f64) {
    let toolbar_h = if toolbar_h.is_finite() && toolbar_h >= 0.0 {
        toolbar_h
    } else {
        SESSION_TOOLBAR_HEIGHT
    };
    let (mon_w, mon_h) =
        if monitor_w.is_finite() && monitor_h.is_finite() && monitor_w > 0.0 && monitor_h > 0.0 {
            (monitor_w, monitor_h)
        } else {
            (FALLBACK_MONITOR_W, FALLBACK_MONITOR_H)
        };

    let max_w = (mon_w * 0.88).floor().max(SESSION_MIN_W.min(mon_w));
    let max_h = (mon_h * 0.86).floor().max(SESSION_MIN_H.min(mon_h));
    let min_w = SESSION_MIN_W.min(max_w);
    let min_h = SESSION_MIN_H.min(max_h);

    if video_w == 0 || video_h == 0 {
        return (
            SESSION_DEFAULT_W.clamp(min_w, max_w),
            SESSION_DEFAULT_H.clamp(min_h, max_h),
        );
    }

    let max_stage_w = max_w;
    let max_stage_h = (max_h - toolbar_h).max(1.0);
    let min_stage_h = (min_h - toolbar_h).max(1.0);
    let aspect = f64::from(video_w) / f64::from(video_h);

    let valid_current =
        current_size.filter(|(w, h)| w.is_finite() && h.is_finite() && *w > 0.0 && *h > 0.0);

    let (mut stage_w, mut stage_h) = match valid_current {
        None => {
            let init_max_w = f64::from(video_w).min(mon_w * 0.82).min(max_stage_w);
            let init_max_h = f64::from(video_h)
                .min((mon_h * 0.82 - toolbar_h).max(1.0))
                .min(max_stage_h);
            if init_max_w / init_max_h > aspect {
                (init_max_h * aspect, init_max_h)
            } else {
                (init_max_w, init_max_w / aspect)
            }
        }
        Some((cur_w, cur_h)) => {
            let cur_stage_w = cur_w.max(1.0);
            let cur_stage_h = (cur_h - toolbar_h).max(1.0);
            if cur_stage_w / cur_stage_h > aspect {
                let target_w = cur_stage_h * aspect;
                if target_w < min_w {
                    (min_w, min_w / aspect)
                } else {
                    (target_w, cur_stage_h)
                }
            } else {
                let target_h = cur_stage_w / aspect;
                if target_h + toolbar_h < min_h {
                    (min_stage_h * aspect, min_stage_h)
                } else {
                    (cur_stage_w, target_h)
                }
            }
        }
    };

    if stage_w < min_w {
        let scale = min_w / stage_w;
        if stage_h * scale <= max_stage_h {
            stage_w = min_w;
            stage_h *= scale;
        }
    }
    if stage_h < min_stage_h {
        let scale = min_stage_h / stage_h;
        if stage_w * scale <= max_stage_w {
            stage_h = min_stage_h;
            stage_w *= scale;
        }
    }

    if stage_w > max_stage_w {
        let scale = max_stage_w / stage_w;
        stage_w *= scale;
        stage_h *= scale;
    }
    if stage_h > max_stage_h {
        let scale = max_stage_h / stage_h;
        stage_w *= scale;
        stage_h *= scale;
    }

    if aspect >= 1.0 {
        let mut win_h = (stage_h + toolbar_h).round().clamp(min_h, max_h);
        let mut win_w = ((win_h - toolbar_h).max(1.0) * aspect).round();
        if win_w > max_w {
            win_h = ((max_w / aspect).floor() + toolbar_h).clamp(min_h, max_h);
            win_w = ((win_h - toolbar_h).max(1.0) * aspect).round().min(max_w);
        } else if win_w < min_w {
            win_h = ((min_w / aspect).ceil() + toolbar_h).clamp(min_h, max_h);
            win_w = ((win_h - toolbar_h).max(1.0) * aspect)
                .round()
                .clamp(min_w, max_w);
        }
        (win_w.clamp(min_w, max_w), win_h)
    } else {
        let mut win_w = stage_w.round().clamp(min_w, max_w);
        let mut win_h = (win_w / aspect + toolbar_h).round();
        if win_h > max_h {
            win_w = ((max_h - toolbar_h).max(1.0) * aspect)
                .floor()
                .clamp(min_w, max_w);
            win_h = (win_w / aspect + toolbar_h).round().min(max_h);
        } else if win_h < min_h {
            win_w = ((min_h - toolbar_h).max(1.0) * aspect)
                .ceil()
                .clamp(min_w, max_w);
            win_h = (win_w / aspect + toolbar_h).round().clamp(min_h, max_h);
        }
        (win_w, win_h.clamp(min_h, max_h))
    }
}

/// 将指定 `sid` 的 `"session-{sid}"` 窗口尺寸调整为与远端视频分辨率严格等比贴合（零黑边）。
///
/// - 全屏态直接返回 `Ok` 空操作，不与系统全屏争抢尺寸；
/// - `preserve_current_scale == false`（首次 `Negotiated` 自动贴合）：
///   仅当全局仅此 1 个 S1 窗口时居中，多路并发时保留级联位置并钳制于显示器边界内（P2-1）；
/// - `preserve_current_scale == true`（一键消除黑边）：基于当前窗口大小收窄黑边侧，不强制移动位置。
#[allow(dead_code)]
pub(crate) fn fit_session_window_to_video(
    app: &AppHandle,
    sid: u64,
    video_w: u32,
    video_h: u32,
    preserve_current_scale: bool,
) -> Result<(f64, f64), String> {
    let label = WindowLabel::Session(sid).to_label_string();
    let Some(win) = app.get_webview_window(&label) else {
        return Err("会话窗口未打开".to_string());
    };
    if win.is_fullscreen().unwrap_or(false) {
        return Ok(window_logical_inner_size(&win).unwrap_or((0.0, 0.0)));
    }

    let (mon_w, mon_h) =
        monitor_logical_size(&win).unwrap_or((FALLBACK_MONITOR_W, FALLBACK_MONITOR_H));
    let current_size = if preserve_current_scale {
        window_logical_inner_size(&win)
    } else {
        None
    };

    let (w, h) = compute_fit_session_window_size(
        video_w,
        video_h,
        mon_w,
        mon_h,
        current_size,
        SESSION_TOOLBAR_HEIGHT,
    );
    win.set_size(LogicalSize::new(w, h))
        .map_err(|e| e.to_string())?;
    if !preserve_current_scale {
        if open_session_windows(app).len() <= 1 {
            let _ = win.center();
        } else {
            apply_cascade_or_clamp_position(&win, 0);
        }
    }
    Ok((w, h))
}

/// 更新指定 `sid` 的 S1 会话窗口标题为 `<device_name> — 显示屏1`（窗口不存在时静默忽略）。
#[allow(dead_code)]
pub(crate) fn set_session_window_title(app: &AppHandle, sid: u64, device_name: &str) {
    let wl = WindowLabel::Session(sid);
    let label = wl.to_label_string();
    if let Some(win) = app.get_webview_window(&label) {
        let _ = win.set_title(&wl.format_title(device_name));
    }
}

/// IPC 命令：将指定 `sid` 已打开的 S1 会话窗口恢复最小化并显示聚焦到前台；
/// 若该会话当前以无头工具模式建立（尚未创建 S1 窗口），则按需创建 `session-{sid}` 并补挂离屏 Metal 图层。
#[allow(dead_code)]
#[tauri::command]
pub async fn focus_session_window(
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
    }
    let sid = resolve_command_session_id(&window, session_id)?;
    focus_session_window_for_sid(app, sid).await
}

async fn focus_session_window_for_sid(app: AppHandle, sid: u64) -> Result<(), String> {
    let st = app.state::<AppState>();
    let label = WindowLabel::Session(sid).to_label_string();
    if let Some(win) = app.get_webview_window(&label) {
        let _ = win.unminimize();
        win.show().map_err(|e| e.to_string())?;
        win.set_focus().map_err(|e| e.to_string())?;
        crate::commands::reconcile_session_window_clipboard_focus(&app, &st, sid);
        return Ok(());
    }
    let Some(entry) = st.get_session_entry(sid) else {
        return Err("会话窗口未打开".to_string());
    };

    enum FocusTarget {
        Active {
            handle_gen: u64,
            watch_only: bool,
            device_name: String,
            video_size: Option<(u32, u32)>,
            needs_upgrade: bool,
            prefer_hardware: bool,
        },
        Pending {
            is_reconnecting: bool,
            watch_only: bool,
            device_name: String,
        },
    }

    let focus_target = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.active.as_ref() {
            if active.disconnecting {
                return Err("会话窗口未打开".to_string());
            }
            FocusTarget::Active {
                handle_gen: active.handle_gen,
                watch_only: active.watch_only,
                device_name: active.meta.device_name.clone(),
                video_size: active.video_size,
                needs_upgrade: !active.meta.media_active,
                prefer_hardware: active.meta.prefer_hardware,
            }
        } else {
            let is_reconnecting = entry.is_auto_reconnect_active();
            let is_connecting = !is_reconnecting && entry.is_connecting_current_epoch();
            if !(is_reconnecting || is_connecting) {
                return Err("会话窗口未打开".to_string());
            }
            let Some((watch_only, ref mut meta)) = slot.last_session_params else {
                return Err("会话窗口未打开".to_string());
            };
            meta.upgrade_headless_to_desktop(true);
            FocusTarget::Pending {
                is_reconnecting,
                watch_only,
                device_name: meta.device_name.clone(),
            }
        }
    };

    let (handle_gen, watch_only, device_name, video_size, needs_upgrade, prefer_hardware) =
        match focus_target {
            FocusTarget::Active {
                handle_gen,
                watch_only,
                device_name,
                video_size,
                needs_upgrade,
                prefer_hardware,
            } => (
                handle_gen,
                watch_only,
                device_name,
                video_size,
                needs_upgrade,
                prefer_hardware,
            ),
            FocusTarget::Pending {
                is_reconnecting,
                watch_only,
                device_name,
            } => {
                ensure_session_window(&app, &st, sid, watch_only)?;
                set_session_window_title(&app, sid, &device_name);
                emit_router::emit_active_sessions_snapshot(&app, &st, Some(sid));
                if is_reconnecting {
                    let max_attempts = crate::commands::AUTO_RECONNECT_MAX_ATTEMPTS;
                    let (attempt, reason) = entry.current_auto_reconnect_status(max_attempts);
                    emit_router::emit_session_update(
                        &app,
                        sid,
                        &rc_ui::session_bridge::SessionUpdate::Reconnecting {
                            attempt,
                            max_attempts,
                            reason,
                        },
                        None,
                    );
                    entry.wake_auto_reconnect();
                } else {
                    emit_router::emit_session_update(
                        &app,
                        sid,
                        &rc_ui::session_bridge::SessionUpdate::Connecting {
                            phase: rc_ui::session_bridge::ConnectPhase::Connecting,
                            watch_only,
                        },
                        None,
                    );
                }
                return Ok(());
            }
        };

    ensure_session_window(&app, &st, sid, watch_only)?;
    set_session_window_title(&app, sid, &device_name);
    if let Some((vw, vh)) = video_size {
        if vw > 0 && vh > 0 {
            let _ = fit_session_window_to_video(&app, sid, vw, vh, false);
        }
    }
    let preallocated_surface = if needs_upgrade {
        let app_pre = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            crate::commands::preallocate_metal_layer_for_session(&app_pre, prefer_hardware)
                .map(rc_ui::metal_attach::MainThreadMetalLayer::into_render_surface)
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };
    let still_pref_snap =
        needs_upgrade.then(|| crate::commands::still_refinement_pref_snapshot(&st));
    let wm_audio_enabled = st.window_mode.is_audio_enabled_for_session(sid);
    let (attach_req, upgraded) = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot
            .active
            .as_mut()
            .filter(|a| a.handle_gen == handle_gen && !a.disconnecting)
        {
            let mut did_upgrade = false;
            if needs_upgrade && !active.meta.media_active {
                if let Some((pref_still, pref_override)) = still_pref_snap {
                    let still_enabled =
                        crate::commands::resolve_still_refinement_for_desktop_upgrade(
                            pref_still,
                            pref_override,
                            active.meta.bitrate_bps,
                        );
                    active.handle.set_still_refinement_enabled(still_enabled);
                }
                active.handle.upgrade_to_desktop(preallocated_surface);
                if active.meta.upgrade_headless_to_desktop(true) {
                    active.handle.send(
                        rc_client_core::session_bridge::SessionCommand::SetClipboardEnabled {
                            enabled: true,
                        },
                    );
                }
                // AUDIO-P0-1：从单应用无头会话升级桌面时尊重单应用静音偏好，避免静音后被盲目解静音。
                active.meta.audio_enabled = active.meta.audio_enabled && wm_audio_enabled;
                let watch = active.watch_only;
                let meta_clone = active.meta.clone();
                slot.last_session_params = Some((watch, meta_clone));
                did_upgrade = true;
            }
            let active = slot.active.as_mut().expect("active present");
            active.handle.send(
                rc_client_core::session_bridge::SessionCommand::SetAudioMuted {
                    muted: !active.meta.audio_enabled,
                },
            );
            active
                .handle
                .send_display_ctrl(rc_client_core::display_ctrl::DisplayControlMsg::ListDisplays);
            let fallback = rc_ui::metal_attach::Frame {
                x: 0.0,
                y: 0.0,
                width: f64::from(active.meta.width.max(1)),
                height: f64::from(active.meta.height.max(1)),
            };
            let req = active
                .handle
                .layer_lease()
                .and_then(|lease| active.begin_attach(lease, fallback));
            (req, did_upgrade)
        } else {
            (None, false)
        }
    };
    if upgraded {
        emit_router::emit_active_sessions_snapshot(&app, &st, Some(sid));
    }
    if !watch_only {
        crate::commands::reconcile_session_window_clipboard_focus(&app, &st, sid);
    }
    if let Some((req_sid, req_gen, lease, frame)) = attach_req {
        crate::attach_layer_on_main_thread(&app, req_sid, req_gen, lease, frame);
    }
    let app_tap = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st_tap = app_tap.state::<AppState>();
        let _ = crate::commands::sync_shortcut_tap_runtime(&app_tap, &st_tap);
    });
    Ok(())
}

/// 在主线程异步销毁仍属于 `(sid, expected_epoch)` 且当前无活动会话的 S1 窗口，
/// 若全局无其他打开的 S1 窗口则将焦点交回主窗口。
pub(crate) fn destroy_session_window_if_epoch(app: &AppHandle, sid: u64, expected_epoch: u64) {
    destroy_session_windows_if_epoch_inner(app, sid, expected_epoch, false);
}

fn destroy_session_windows_if_epoch_inner(
    app: &AppHandle,
    sid: u64,
    expected_epoch: u64,
    close_tool_windows: bool,
) {
    let st = app.state::<AppState>();
    if let Some(entry) = st.get_session_entry(sid) {
        entry
            .programmatic_close_epoch
            .store(expected_epoch, std::sync::atomic::Ordering::Release);
    }
    let app_main = app.clone();
    let _ = app.run_on_main_thread(move || {
        let st = app_main.state::<AppState>();
        let should_destroy = match st.get_session_entry(sid) {
            Some(entry) => {
                let still_same_epoch =
                    entry.open_epoch.load(std::sync::atomic::Ordering::Acquire) == expected_epoch;
                let has_active = entry
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .active
                    .is_some();
                still_same_epoch && !has_active
            }
            None => true,
        };
        if should_destroy {
            let labels_to_close: &[WindowLabel] = if close_tool_windows {
                &[
                    WindowLabel::Session(sid),
                    WindowLabel::Terminal(sid),
                    WindowLabel::Transfer(sid),
                    WindowLabel::PortMap(sid),
                ]
            } else {
                &[WindowLabel::Session(sid)]
            };
            for wl in labels_to_close {
                let label = wl.to_label_string();
                if let Some(win) = app_main.get_webview_window(&label) {
                    let _ = win.destroy();
                }
            }
            let other_sessions_open = open_session_windows(&app_main)
                .iter()
                .any(|(other_sid, _)| *other_sid != sid);
            if !other_sessions_open && !st.is_main_hidden_to_tray() {
                if let Some(main_win) = app_main.get_webview_window("main") {
                    let _ = main_win.unminimize();
                    let _ = main_win.show();
                    let _ = main_win.set_focus();
                }
            }
        }
    });
}

/// 纯逻辑判定：`close_session_window` 在同一会话仍存在其他共享工具窗/单应用代理且未显式请求锁屏断连时，
/// 应仅销毁 `"session-{sid}"` 窗口由 `WindowEvent::Destroyed` 平滑降级回 `tools_only`（MODE-P1-1 / P1-6）。
#[must_use]
pub(crate) fn should_downgrade_session_window_on_close(
    lock_remote: Option<bool>,
    has_other_windows_for_this_session: bool,
) -> bool {
    lock_remote != Some(true) && has_other_windows_for_this_session
}

/// IPC 命令：关闭指定 `sid` 的 S1 窗口；若本会话仍有单应用代理/选择器/工具窗共享连接且未显式请求断连锁屏，
/// 则平滑降级回 `tools_only`；否则在阻塞池仅断开该路会话、销毁 `session-{sid}`，绝不影响其他并发会话（MODE-P1-1）。
#[allow(dead_code)]
#[tauri::command]
pub async fn close_session_window(
    lock_remote: Option<bool>,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    let (sid, label, should_downgrade) = {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
        let sid = resolve_command_session_id(&window, session_id)?;
        let label = WindowLabel::Session(sid).to_label_string();
        let has_other = labels::has_other_windows_for_session(&app, &st, sid, &label)
            || st.window_mode.is_picker_open_for_session(sid)
            || st.window_mode.has_desired_apps_for_session(sid);
        (
            sid,
            label,
            should_downgrade_session_window_on_close(lock_remote, has_other),
        )
    };
    if should_downgrade {
        let app_main = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(win) = app_main.get_webview_window(&label) {
                let _ = win.destroy();
            }
            let st_main = app_main.state::<AppState>();
            let other_sessions_open = open_session_windows(&app_main)
                .iter()
                .any(|(other_sid, _)| *other_sid != sid);
            if !other_sessions_open && !st_main.is_main_hidden_to_tray() {
                if let Some(main_win) = app_main.get_webview_window("main") {
                    let _ = main_win.unminimize();
                    let _ = main_win.show();
                    let _ = main_win.set_focus();
                }
            }
        });
        return Ok(());
    }
    let app_bg = app.clone();
    let close_epoch = tauri::async_runtime::spawn_blocking(move || {
        crate::commands::disconnect_session_with_lock(&app_bg, sid, lock_remote)
    })
    .await
    .map_err(|e| format!("关闭会话窗口任务异常：{e}"))?;
    destroy_session_windows_if_epoch_inner(&app, sid, close_epoch, true);
    Ok(())
}

/// IPC 命令：一键消除指定 `sid` 的 S1 会话窗口黑边（按当前已协商视频分辨率贴合窗口比例）。
#[allow(dead_code)]
#[tauri::command]
pub fn fit_session_window(
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let video_size = state.get_session_entry(sid).and_then(|entry| {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.active.as_ref().and_then(|active| active.video_size)
    });
    let Some((vw, vh)) = video_size else {
        return Err("当前会话尚未协商画面分辨率".to_string());
    };
    fit_session_window_to_video(&app, sid, vw, vh, true)?;
    Ok(())
}

/// 查询指定 `sid` 的 S1 会话窗口当前是否处于 macOS 原生全屏状态。
#[allow(dead_code)]
#[tauri::command]
pub fn is_session_fullscreen(
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<bool, String> {
    app.state::<AppState>().require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let label = WindowLabel::Session(sid).to_label_string();
    let Some(win) = app.get_webview_window(&label) else {
        return Ok(false);
    };
    win.is_fullscreen()
        .map_err(|e| format!("查询会话窗口全屏状态失败: {e}"))
}

/// 设置指定 `sid` 的 S1 会话窗口原生全屏状态（保持同一 NSWindow 与 sibling CAMetalLayer 可见）。
#[allow(dead_code)]
#[tauri::command]
pub fn set_session_fullscreen(
    fullscreen: bool,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<bool, String> {
    app.state::<AppState>().require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let label = WindowLabel::Session(sid).to_label_string();
    let Some(win) = app.get_webview_window(&label) else {
        return Err("会话窗口未打开".to_string());
    };
    win.set_fullscreen(fullscreen)
        .map_err(|e| format!("切换会话窗口全屏失败: {e}"))?;
    Ok(fullscreen)
}

/// 切换指定 `sid` 的 S1 会话窗口原生全屏状态并返回切换后的目标状态。
#[allow(dead_code)]
#[tauri::command]
pub fn toggle_session_fullscreen(
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<bool, String> {
    app.state::<AppState>().require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let label = WindowLabel::Session(sid).to_label_string();
    let Some(win) = app.get_webview_window(&label) else {
        return Err("会话窗口未打开".to_string());
    };
    let current = win
        .is_fullscreen()
        .map_err(|e| format!("查询会话窗口全屏状态失败: {e}"))?;
    let next = !current;
    win.set_fullscreen(next)
        .map_err(|e| format!("切换会话窗口全屏失败: {e}"))?;
    Ok(next)
}

#[cfg(test)]
mod tests;
