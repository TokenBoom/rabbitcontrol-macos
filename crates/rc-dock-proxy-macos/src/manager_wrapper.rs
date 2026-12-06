//! 动态 `.app` wrapper 构建、固定槽位 ID、自更新 SHA-256 采样与 macOS 14+ `yieldActivation`。

use std::fmt;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::ipc::{ParentToProxyControl, ProxySecurityState, ProxyToParentControl};
use crate::ipc_security::current_uid;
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
    /// 用户请求将指定窗口从独立代理分离回主控制面板。
    fn on_detach_window(&self, _window_id: u32) {}
    /// 用户请求退出当前代理对应的远端应用。
    fn on_quit_remote_app(&self, _app_id: &str) {}
    /// 用户从代理安全菜单切换被控端防窥模式（`"off"` | `"privacy"` | `"black"`）。
    fn on_set_privacy_mode(&self, _mode: String) {}
    /// 用户请求唤起主面板并打开隐私屏保样式配置。
    fn on_open_privacy_style_config(&self) {}
    /// 用户从代理安全菜单切换被控端本机静音运行。
    fn on_toggle_host_mute(&self) {}
    /// 用户从代理安全菜单切换远控结束自动锁屏。
    fn on_toggle_lock_on_exit(&self) {}
    /// 用户从代理安全菜单请求立即锁定被控端屏幕。
    fn on_lock_remote_screen(&self) {}
    /// 用户点击锁屏横幅「输入密码解锁」：唤起主面板并聚焦本人桌面解锁密码框。
    fn on_open_desktop_unlock(&self) {}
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

/// 清洗并组合代理应用在 Dock 与 `Cmd+Tab` 中的展示名称：
/// 当提供非空远端设备名时渲染为 `"<AppName> · <DeviceName>"`（UX-P1-3），清晰区分远端与本机应用。
#[must_use]
pub fn format_proxy_bundle_display_name(
    display_name: &str,
    remote_device_name: Option<&str>,
) -> String {
    let app = sanitize_app_title(display_name);
    let Some(raw_dev) = remote_device_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return app;
    };
    let clean_dev: String = raw_dev
        .chars()
        .filter(|&c| !matches!(c, '/' | '\\' | ':' | '\0' | '\r' | '\n' | '\t'))
        .take(32)
        .collect();
    let clean_dev = clean_dev.trim().trim_matches('.');
    if clean_dev.is_empty() {
        app
    } else {
        format!("{app} · {clean_dev}")
    }
}

/// 可执行文件快速元信息指纹（`(dev, ino, mtime, len)`），用于 `verify_exe_not_updated` 零读盘快路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExeStatFingerprint {
    /// 所在设备号。
    pub dev: u64,
    /// inode 编号。
    pub ino: u64,
    /// 修改时间（秒）。
    pub mtime_sec: i64,
    /// 修改时间（纳秒）。
    pub mtime_nsec: i64,
    /// 文件字节长度。
    pub len: u64,
}

/// 读取指定路径的 `(dev, ino, mtime, len)` 元信息指纹。
pub fn file_stat_fingerprint(path: &Path) -> io::Result<ExeStatFingerprint> {
    let meta = std::fs::metadata(path)?;
    Ok(ExeStatFingerprint {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        len: meta.len(),
    })
}

/// 读取当前运行可执行文件在磁盘上的 `(dev, ino, mtime, len)` 元信息指纹。
pub fn current_exe_stat_fingerprint() -> io::Result<ExeStatFingerprint> {
    let exe = std::env::current_exe()?;
    file_stat_fingerprint(&exe)
}

/// 创建并校验 `cache_root` 缓存根目录：非符号链接、真实目录、属主为当前 `getuid()` 且权限严格为 `0700`。
pub fn ensure_private_cache_root(cache_root: &Path) -> io::Result<()> {
    let uid = current_uid();
    match std::fs::symlink_metadata(cache_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cache_root is not a real directory: {}",
                        cache_root.display()
                    ),
                ));
            }
            if meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cache_root {} owned by uid {}, expected {}",
                        cache_root.display(),
                        meta.uid(),
                        uid
                    ),
                ));
            }
            if (meta.mode() & 0o7777) != 0o700 {
                std::fs::set_permissions(cache_root, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = cache_root.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(cache_root) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
            let meta = std::fs::symlink_metadata(cache_root)?;
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cache_root failed post-create validation: {}",
                        cache_root.display()
                    ),
                ));
            }
            std::fs::set_permissions(cache_root, std::fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// 清扫 `DockProxies` 缓存目录下的全部历史残留槽位子目录（先校验非符号链接，绝不跟随符号链接删除外部目录）。
pub fn sweep_stale_cache_dir(cache_root: &Path) {
    let Ok(root_meta) = std::fs::symlink_metadata(cache_root) else {
        return;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() || root_meta.uid() != current_uid()
    {
        return;
    }
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            let _ = std::fs::remove_file(&path);
        } else {
            let _ = std::fs::remove_dir_all(&path);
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

/// 在指定槽位构建动态 `.app` wrapper（`0700` 校验 + 非符号链接防写穿 + symlink 指向 `target_exe` +
/// 固定 `slot<N>` `Info.plist` + `"<AppName> · <DeviceName>"` 展示名 + 合成角标 PNG）。
pub fn build_proxy_app_wrapper(
    cache_root: &Path,
    slot: usize,
    display_name: &str,
    remote_device_name: Option<&str>,
    target_exe: &Path,
    composited_icon_png: &[u8],
) -> io::Result<BuiltProxyWrapper> {
    ensure_private_cache_root(cache_root)?;

    let slot_dir = cache_root.join(format!("slot{slot}"));
    if let Ok(meta) = std::fs::symlink_metadata(&slot_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            std::fs::remove_file(&slot_dir)?;
        } else {
            std::fs::remove_dir_all(&slot_dir)?;
        }
    }

    let bundle_display_name = format_proxy_bundle_display_name(display_name, remote_device_name);
    let sanitized_bundle_folder = sanitize_app_title(display_name);
    let app_bundle_dir = slot_dir.join(format!("{sanitized_bundle_folder}.app"));
    let contents_dir = app_bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let resources_dir = contents_dir.join("Resources");
    std::fs::create_dir_all(&macos_dir)?;
    std::fs::create_dir_all(&resources_dir)?;

    // 校验目标目录链均非符号链接后再写入文件。
    for dir in [
        &slot_dir,
        &app_bundle_dir,
        &contents_dir,
        &macos_dir,
        &resources_dir,
    ] {
        let meta = std::fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("unexpected symlink in wrapper tree: {}", dir.display()),
            ));
        }
    }

    let exec_symlink = macos_dir.join(PROXY_EXEC_NAME);
    std::os::unix::fs::symlink(target_exe, &exec_symlink)?;

    let icon_png_path = resources_dir.join("AppIcon.png");
    std::fs::write(&icon_png_path, composited_icon_png)?;

    let bundle_id = slot_bundle_id(slot);
    let escaped_name = xml_escape(&bundle_display_name);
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
///
/// 全程包裹在 `objc2::rc::autoreleasepool` 中，防止在无外层 RunLoop pool 的后台线程泄漏 autoreleased ObjC 对象。
#[cfg(target_os = "macos")]
pub(crate) fn activate_proxy_pid_once(pid: i32) {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::Bool;
    use objc2_app_kit::{NSApplication, NSApplicationActivationOptions, NSRunningApplication};
    use objc2_foundation::{MainThreadMarker, NSOperationQueue};

    fn yield_and_activate_on_main(mtm: MainThreadMarker, pid: i32) {
        autoreleasepool(|_| {
            let app = NSApplication::sharedApplication(mtm);
            // SAFETY: 运行期通过 `respondsToSelector:` 检查 macOS 14+ `yieldActivationToApplicationWithProcessIdentifier:`，
            // 仅在系统支持时调用，避免在 macOS 13 上抛 unrecognized selector 异常。
            unsafe {
                let sel = objc2::sel!(yieldActivationToApplicationWithProcessIdentifier:);
                let supported: Bool = msg_send![&app, respondsToSelector: sel];
                if supported.as_bool() {
                    let _: () =
                        msg_send![&app, yieldActivationToApplicationWithProcessIdentifier: pid];
                }
            }
            if let Some(running) =
                NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            {
                #[allow(deprecated)]
                let opts = NSApplicationActivationOptions::ActivateIgnoringOtherApps;
                let _ = running.activateWithOptions(opts);
            }
        });
    }

    autoreleasepool(|_| {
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
    });
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn activate_proxy_pid_once(_pid: i32) {}

pub(crate) fn dispatch_child_control_to_sink(
    sink: &dyn DockProxyActionSink,
    app_key: &str,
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
        ProxyToParentControl::DetachWindow { window_id } => {
            sink.on_detach_window(window_id);
        }
        ProxyToParentControl::QuitRemoteApp => {
            sink.on_quit_remote_app(app_key);
        }
        ProxyToParentControl::SetPrivacyMode { mode } => {
            sink.on_set_privacy_mode(mode);
        }
        ProxyToParentControl::OpenPrivacyStyleConfig => {
            sink.on_open_privacy_style_config();
        }
        ProxyToParentControl::ToggleHostMute => {
            sink.on_toggle_host_mute();
        }
        ProxyToParentControl::ToggleLockOnExit => {
            sink.on_toggle_lock_on_exit();
        }
        ProxyToParentControl::LockRemoteScreenNow => {
            sink.on_lock_remote_screen();
        }
        ProxyToParentControl::OpenDesktopUnlock => {
            sink.on_open_desktop_unlock();
        }
        ProxyToParentControl::Hello { .. }
        | ProxyToParentControl::ReopenRequested
        | ProxyToParentControl::FirstWindowShown { .. }
        | ProxyToParentControl::WillTerminate => {}
    }
}

/// 回收已断开子进程句柄，先短暂轮询 `try_wait` 等待优雅退出，超时则强杀并 `wait` 杜绝僵尸进程。
pub(crate) fn reap_child_process(mut child: Child) {
    for _ in 0..10 {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl crate::manager::DockProxyCoordinator {
    /// 非破坏性切换代理写门禁（专供控制端 macOS 系统锁屏/休眠使用，P0-1）：
    /// 立即原子更新 `client_locked`（拦截 UDS 写/交互帧与远端通知）并向活跃代理广播有效只读态以立即释键，
    /// 绝不杀死代理子进程、不在主线程执行 `child.wait()`/`remove_dir_all`，也不清空 `metadata_by_app`。
    pub fn set_write_gate_locked(&self, locked: bool) {
        self.client_locked.store(locked, Ordering::Release);
        self.ipc_server()
            .broadcast_control(&ParentToProxyControl::SetWatchOnly {
                watch_only: locked || self.is_watch_only(),
            });
    }

    /// 解除单个窗口的 UDS 本地路由与视频待发队列（`DetachWindow` 本地分离单窗时防帧堆积）。
    pub fn unbind_local_window(&self, window_id: u32) {
        self.ipc_server().unbind_window_route(window_id);
    }

    /// 同步最新安全状态摘要至缓存并广播至全部活跃代理进程（防窥 / 被控静音 / 自动锁屏 / 链路加密 / 本人解锁能力）。
    pub fn set_security_state(&self, security: ProxySecurityState) {
        self.update_cached_security_state(security.clone());
        self.ipc_server()
            .broadcast_control(&ParentToProxyControl::SetSecurityState { security });
    }

    /// 将远端光标形状同步转发至活跃单应用代理进程（锁屏态或无活跃代理时静默跳过，UX-P0-6）。
    pub fn forward_cursor_shape(&self, cursor_kind: &str) {
        if self.is_client_locked() || !self.has_active_proxies() {
            return;
        }
        let trimmed = cursor_kind.trim();
        let wire = if trimmed.is_empty() { "arrow" } else { trimmed };
        self.ipc_server()
            .broadcast_control(&ParentToProxyControl::CursorUpdate {
                cursor_kind: wire.to_string(),
            });
    }
}
