//! 动态 `.app` wrapper 构建、固定槽位 ID、自更新 SHA-256 采样与 macOS 14+ `yieldActivation`。

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ipc::ProxyToParentControl;
use rc_client_core::display_ctrl::DisplayControlMsg;
use rc_input::InputEvent;
use sha2::{Digest, Sha256};

/// 固定有界 Dock 代理槽位上限（`slot0..slot7`，避免无限 Bundle ID 污染 LaunchServices DB）。
pub const MAX_DOCK_PROXY_SLOTS: usize = 8;

/// 代理窗口激活抢焦的 4 档重试延迟（毫秒：`60 / 140 / 260 / 480ms`）。
pub const ACTIVATE_RETRY_DELAYS_MS: [u64; 4] = [60, 140, 260, 480];

/// 代理 `.app` 内部符号链接可执行文件名。
pub const PROXY_EXEC_NAME: &str = "RabbitControlProxy";

/// 协调器返回的结构化错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockProxyError {
    /// 客户端处于锁定状态，禁止拉起或交互代理窗口。
    ClientLocked,
    /// 所有 8 个固定槽位均已占满。
    SlotsExhausted,
    /// 自更新已在磁盘替换应用二进制，拒绝跨版本混跑（需重启 RabbitControl）。
    BinaryUpdatedRestartRequired {
        /// 启动期锁定的 SHA-256。
        expected: String,
        /// 当前磁盘读取到的 SHA-256。
        actual: String,
    },
    /// 底层文件系统 / 套接字 / 进程启动错误。
    Io(String),
}

impl fmt::Display for DockProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClientLocked => write!(f, "客户端已锁定，禁止启动或操作单应用窗口"),
            Self::SlotsExhausted => {
                write!(
                    f,
                    "最多同时支持 {MAX_DOCK_PROXY_SLOTS} 个独立 Dock 应用代理"
                )
            }
            Self::BinaryUpdatedRestartRequired { .. } => {
                write!(
                    f,
                    "检测到 RabbitControl 已完成新版本更新，请重启应用后再打开单应用窗口"
                )
            }
            Self::Io(msg) => write!(f, "Dock 代理启动失败: {msg}"),
        }
    }
}

impl std::error::Error for DockProxyError {}

/// 将代理进程发回的交互与控制事件桥接到 `rc-ui` / `SessionHandle` 的解耦回调接口。
pub trait DockProxyActionSink: Send + Sync {
    /// 发送窗口键鼠输入事件。
    fn send_window_input(&self, _window_id: u32, _event: InputEvent) {}
    /// 发送本地 IME 提交的 Unicode 文本。
    fn send_window_unicode_text(&self, _window_id: u32, _text: String) {}
    /// 发送窗口控制面 `DisplayControlMsg`（缩放、聚焦、安全关窗、IDR 请求等）。
    fn send_window_ctrl(&self, _msg: DisplayControlMsg) {}
    /// 发起本地拖入文件流传输。
    fn start_window_file_drop(&self, _window_id: u32, _x: i32, _y: i32, _path: PathBuf) {}
    /// 取消正在接收的远端拖出文件流。
    fn cancel_window_file_drop(&self, _blob_id: u64) {}
    /// 通知核心会话指定窗口流已成功解码 IDR（闭环 `IdrController`）。
    fn notify_window_idr_decoded(&self, _stream_id: u8, _frame_seq: u64) {}
    /// 用户点击悬浮栏静音切换按钮。
    fn on_toggle_audio_mute(&self) {}
    /// `Cmd+V` 粘贴快捷键前请求刷新剪贴板同步。
    fn on_before_paste_shortcut(&self) {}
    /// 用户请求唤起主控面板。
    fn on_open_main_panel(&self) {}
    /// 用户主动关闭或退出代理进程（如 `Cmd+Q` / Dock 退出）时回调，严格早于 `on_proxy_list_changed`。
    fn on_proxy_closed_by_user(&self, _app_id: &str) {}
    /// 活跃代理应用列表发生变化时通知 UI。
    fn on_proxy_list_changed(&self, _active_apps: Vec<String>) {}
}

/// 空操作动作接收器（供测试或无会话上下文使用）。
#[derive(Debug, Default)]
pub struct NoopActionSink;

impl DockProxyActionSink for NoopActionSink {}

/// 可注入磁盘 SHA-256 提供器类型（生产默认读取 `current_exe()`，测试可模拟自更新）。
pub type ExeShaProvider = Arc<dyn Fn() -> std::io::Result<String> + Send + Sync>;

/// [`DockProxyCoordinator`] 配置项。
#[derive(Clone)]
pub struct DockProxyConfig {
    /// 动态 `.app` wrapper 缓存根目录（默认 `~/Library/Caches/RabbitControl/DockProxies/`）。
    pub cache_root: PathBuf,
    /// 自定义 UDS 路径（`None` 时按 `$TMPDIR/rc-dock-<pid>.sock` 自动计算）。
    pub socket_path: Option<PathBuf>,
    /// 可选自定义 RabbitControl 品牌角标 PNG 字节（`None` 使用内置矢量角标）。
    pub brand_icon_png: Option<Vec<u8>>,
    /// 是否实际拉起子进程（生产恒为 `true`；纯槽位/wrapper 单元测试可置 `false`）。
    pub spawn_processes: bool,
    /// 可选自定义可执行文件 SHA-256 采样器（用于测试模拟自更新替换 `.app`）。
    pub exe_sha_provider: Option<ExeShaProvider>,
}

impl Default for DockProxyConfig {
    fn default() -> Self {
        Self {
            cache_root: default_dock_proxies_cache_root(),
            socket_path: None,
            brand_icon_png: None,
            spawn_processes: true,
            exe_sha_provider: None,
        }
    }
}

/// 返回默认 Dock 代理缓存根目录：`~/Library/Caches/RabbitControl/DockProxies`。
#[must_use]
pub fn default_dock_proxies_cache_root() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join("Library")
        .join("Caches")
        .join("RabbitControl")
        .join("DockProxies")
}

/// 返回第 `slot`（`0..8`）号固定槽位的静态 Bundle ID。
#[must_use]
pub fn slot_bundle_id(slot: usize) -> String {
    format!("com.rabbitcontrol.dockproxy.slot{slot}")
}

/// 清洗远端应用展示名，使其安全用于 `.app` 目录名与 `Info.plist`。
#[must_use]
pub fn sanitize_app_title(raw: &str) -> String {
    let trimmed = raw.trim();
    let cleaned: String = trimmed
        .chars()
        .filter(|&c| !matches!(c, '/' | '\\' | ':' | '\0' | '\r' | '\n' | '\t'))
        .take(48)
        .collect();
    let cleaned = cleaned.trim().trim_matches('.');
    if cleaned.is_empty() {
        "RemoteApp".to_string()
    } else {
        cleaned.to_string()
    }
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 计算指定文件的 SHA-256 小写十六进制指纹。
pub fn compute_file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// 计算当前运行可执行文件在磁盘上的 SHA-256 指纹。
pub fn current_exe_sha256() -> std::io::Result<String> {
    let exe = std::env::current_exe()?;
    compute_file_sha256(&exe)
}

/// 清扫 `DockProxies` 缓存目录下的全部历史残留槽位子目录。
pub fn sweep_stale_cache_dir(cache_root: &Path) {
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// 构建的单个槽位 `.app` wrapper 产物路径集合。
#[derive(Debug, Clone)]
pub struct BuiltProxyWrapper {
    /// 分配到的槽位序号（`0..MAX_DOCK_PROXY_SLOTS`）。
    pub slot: usize,
    /// 固定 Bundle ID（`com.rabbitcontrol.dockproxy.slot<N>`）。
    pub bundle_id: String,
    /// 槽位根目录（`<cache_root>/slot<N>`）。
    pub slot_dir: PathBuf,
    /// `.app` 包目录（`<slot_dir>/<SanitizedTitle>.app`）。
    pub app_bundle_dir: PathBuf,
    /// `Contents/MacOS/RabbitControlProxy` 符号链接路径。
    pub exec_symlink: PathBuf,
    /// `Contents/Info.plist` 路径。
    pub info_plist: PathBuf,
    /// `Contents/Resources/AppIcon.png` 路径。
    pub icon_png_path: PathBuf,
}

/// 在指定槽位构建动态 `.app` wrapper（symlink 指向 `target_exe` + 固定 `slot<N>` `Info.plist` + 合成角标 PNG）。
pub fn build_proxy_app_wrapper(
    cache_root: &Path,
    slot: usize,
    display_name: &str,
    target_exe: &Path,
    composited_icon_png: &[u8],
) -> std::io::Result<BuiltProxyWrapper> {
    let slot_dir = cache_root.join(format!("slot{slot}"));
    if slot_dir.exists() {
        let _ = std::fs::remove_dir_all(&slot_dir);
    }
    let sanitized = sanitize_app_title(display_name);
    let app_bundle_dir = slot_dir.join(format!("{sanitized}.app"));
    let contents_dir = app_bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let resources_dir = contents_dir.join("Resources");
    std::fs::create_dir_all(&macos_dir)?;
    std::fs::create_dir_all(&resources_dir)?;

    let exec_symlink = macos_dir.join(PROXY_EXEC_NAME);
    std::os::unix::fs::symlink(target_exe, &exec_symlink)?;

    let icon_png_path = resources_dir.join("AppIcon.png");
    std::fs::write(&icon_png_path, composited_icon_png)?;

    let bundle_id = slot_bundle_id(slot);
    let escaped_name = xml_escape(&sanitized);
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>{escaped_name}</string>
    <key>CFBundleExecutable</key>
    <string>{PROXY_EXEC_NAME}</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>{escaped_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSUIElement</key>
    <false/>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
"#
    );
    let info_plist = contents_dir.join("Info.plist");
    std::fs::write(&info_plist, plist)?;

    Ok(BuiltProxyWrapper {
        slot,
        bundle_id,
        slot_dir,
        app_bundle_dir,
        exec_symlink,
        info_plist,
        icon_png_path,
    })
}

/// 在 macOS 上向目标代理 PID 让渡激活权（macOS 14+ `yieldActivation`）并调用 `NSRunningApplication::activate`。
#[cfg(target_os = "macos")]
pub(crate) fn activate_proxy_pid_once(pid: i32) {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::runtime::Bool;
    use objc2_app_kit::{NSApplication, NSApplicationActivationOptions, NSRunningApplication};
    use objc2_foundation::{MainThreadMarker, NSOperationQueue};

    fn yield_and_activate_on_main(mtm: MainThreadMarker, pid: i32) {
        let app = NSApplication::sharedApplication(mtm);
        // SAFETY: 运行期通过 `respondsToSelector:` 检查 macOS 14+ `yieldActivationToApplicationWithProcessIdentifier:`，
        // 仅在系统支持时调用，避免在 macOS 13 上抛 unrecognized selector 异常。
        unsafe {
            let sel = objc2::sel!(yieldActivationToApplicationWithProcessIdentifier:);
            let supported: Bool = msg_send![&app, respondsToSelector: sel];
            if supported.as_bool() {
                let _: () = msg_send![&app, yieldActivationToApplicationWithProcessIdentifier: pid];
            }
        }
        if let Some(running) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
            #[allow(deprecated)]
            let opts = NSApplicationActivationOptions::ActivateIgnoringOtherApps;
            let _ = running.activateWithOptions(opts);
        }
    }

    if let Some(mtm) = MainThreadMarker::new() {
        yield_and_activate_on_main(mtm, pid);
    } else {
        // 后台重试线程必须派发至主队列顺序执行 `yieldActivation` + `activateWithOptions`，
        // 确保 macOS 14+ 协同激活权让渡严格先于目标进程激活生效。
        let block = RcBlock::new(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                yield_and_activate_on_main(mtm, pid);
            }
        });
        let main_q = NSOperationQueue::mainQueue();
        // SAFETY: 向主队列投递异步 block 执行 macOS 14+ `yieldActivation` 与代理激活。
        unsafe {
            main_q.addOperationWithBlock(&block);
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn activate_proxy_pid_once(_pid: i32) {}

pub(crate) fn dispatch_child_control_to_sink(
    sink: &dyn DockProxyActionSink,
    msg: ProxyToParentControl,
) {
    match msg {
        ProxyToParentControl::Input { window_id, event } => {
            if let Some(ev) = event.to_input_event() {
                sink.send_window_input(window_id, ev);
            }
        }
        ProxyToParentControl::UnicodeText { window_id, text } => {
            sink.send_window_unicode_text(window_id, text);
        }
        ProxyToParentControl::ResizeWindow {
            window_id,
            width,
            height,
        } => {
            sink.send_window_ctrl(DisplayControlMsg::WindowResizeReq {
                window_id,
                width,
                height,
                x: None,
                y: None,
            });
        }
        ProxyToParentControl::FocusWindow { window_id } => {
            sink.send_window_ctrl(DisplayControlMsg::WindowFocusReq { window_id });
        }
        ProxyToParentControl::CloseRemoteWindow { window_id }
        | ProxyToParentControl::WindowClosedByUser { window_id } => {
            sink.send_window_ctrl(DisplayControlMsg::WindowCloseReq { window_id });
        }
        ProxyToParentControl::FileDrop {
            window_id,
            x,
            y,
            file_paths,
        } => {
            for path in file_paths {
                sink.start_window_file_drop(window_id, x, y, PathBuf::from(path));
            }
        }
        ProxyToParentControl::CancelIncomingDrop { blob_id } => {
            sink.cancel_window_file_drop(blob_id);
        }
        ProxyToParentControl::ToggleAudioMute => sink.on_toggle_audio_mute(),
        ProxyToParentControl::BeforePasteShortcut => sink.on_before_paste_shortcut(),
        ProxyToParentControl::OpenMainPanel => sink.on_open_main_panel(),
        ProxyToParentControl::IdrDecoded {
            stream_id,
            frame_seq,
        } => {
            sink.notify_window_idr_decoded(stream_id, frame_seq);
        }
        ProxyToParentControl::RequestIdr { stream_id, reason } => {
            sink.send_window_ctrl(DisplayControlMsg::WindowRequestIdr { stream_id, reason });
        }
        ProxyToParentControl::Hello { .. }
        | ProxyToParentControl::ReopenRequested
        | ProxyToParentControl::FirstWindowShown { .. }
        | ProxyToParentControl::WillTerminate => {}
    }
}
