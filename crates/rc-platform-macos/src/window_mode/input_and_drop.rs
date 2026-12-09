//! macOS 单应用窗口静默输入路由、CarbonCore 拖出监听与安全非阻塞拖入文件投递适配。
//!
//! 职责边界（Wave 2B）：
//! - 将 `rc-input-macos` 的 `MacosWindowInputRouter` 适配为 `WindowSilentInputRouter`；
//! - 将 `rc-input-macos` 的 `MacosDragOutMonitor` 适配为 `WindowDragOutMonitor`；
//! - 实现 `deliver_dropped_file_to_window`：安全校验并将拖入文件复制到持久接收目录后，
//!   在短后台线程非阻塞投递给目标应用（或 Finder 定位），绝不阻塞媒体/会话主循环。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Stdio;

use rc_client_core::window_platform::{
    WindowDragOutEvent, WindowDragOutMonitor, WindowSilentInputRouter,
};

#[cfg(target_os = "macos")]
use super::{ax_lookup, catalog};

/// 默认拖入接收子目录名（落盘于 `~/Downloads/RabbitControlDrops`，避免随临时目录清理丢失）。
pub const DROP_RECEIVE_DIR_NAME: &str = "RabbitControlDrops";

/// 解析宿主机安全文件拖入持久化目录。
#[must_use]
pub fn default_drop_receive_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home)
            .join("Downloads")
            .join(DROP_RECEIVE_DIR_NAME)
    } else {
        std::env::temp_dir().join(DROP_RECEIVE_DIR_NAME)
    }
}

/// 规范化单段文件名，防路径穿越或空名。
#[must_use]
pub fn sanitize_dropped_filename(file_path: &Path) -> String {
    let raw = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dropped_file");
    let cleaned: String = raw
        .chars()
        .filter(|&c| !matches!(c, '/' | '\\' | '\0' | '\r' | '\n'))
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "dropped_file".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 为目标目录中的文件名生成不冲突的唯一候选落盘路径（使用 `symlink_metadata` 绝不跟随悬空符号链接）。
#[must_use]
pub fn unique_drop_destination(dest_dir: &Path, filename: &str) -> PathBuf {
    let candidate = dest_dir.join(filename);
    if fs::symlink_metadata(&candidate).is_err() {
        return candidate;
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("dropped_file");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    for idx in 1..=9999u32 {
        let name = if ext.is_empty() {
            format!("{stem} ({idx})")
        } else {
            format!("{stem} ({idx}).{ext}")
        };
        let next = dest_dir.join(name);
        if fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }
    dest_dir.join(format!(
        "{stem}-{}.{}",
        std::process::id(),
        if ext.is_empty() { "bin" } else { ext }
    ))
}

fn candidate_drop_path(dest_dir: &Path, filename: &str, idx: u32) -> PathBuf {
    if idx == 0 {
        return dest_dir.join(filename);
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("dropped_file");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let name = if ext.is_empty() {
        format!("{stem} ({idx})")
    } else {
        format!("{stem} ({idx}).{ext}")
    };
    dest_dir.join(name)
}

fn ensure_non_symlink_directory(dest_dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dest_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!(
                    "拒绝向符号链接或非目录目标写入拖入文件: {}",
                    dest_dir.display()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dest_dir)
                .map_err(|e| format!("创建拖入文件接收目录失败 ({}): {e}", dest_dir.display()))?;
            let meta = fs::symlink_metadata(dest_dir)
                .map_err(|e| format!("校验接收目录失败 ({}): {e}", dest_dir.display()))?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!(
                    "拒绝向符号链接或非目录目标写入拖入文件: {}",
                    dest_dir.display()
                ));
            }
            Ok(())
        }
        Err(err) => Err(format!(
            "读取拖入接收目录元数据失败 ({}): {err}",
            dest_dir.display()
        )),
    }
}

/// 将经 `WindowDropEngine` 落盘完成的临时文件安全原子复制到接收目录并返回持久路径（P0-5）。
///
/// 防线：
/// 1. 校验源路径与 `dest_dir` 均非符号链接；
/// 2. 目标文件使用 `create_new(true)` + `O_NOFOLLOW` 原子创建并 `io::copy`，彻底消除悬空符号链接写与 TOCTOU；
/// 3. 重名后缀达上限时返回 `Err`，绝不静默覆盖既有文件。
pub fn copy_dropped_file_to_dir(file_path: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    copy_dropped_file_to_dir_with_limit(file_path, dest_dir, 9999)
}

/// 同 [`copy_dropped_file_to_dir`]，支持显式指定重名后缀上限（便于外置回归单测验证超限拒绝覆盖）。
pub fn copy_dropped_file_to_dir_with_limit(
    file_path: &Path,
    dest_dir: &Path,
    max_suffix: u32,
) -> Result<PathBuf, String> {
    copy_dropped_file_to_dir_named(file_path, dest_dir, None, max_suffix)
}

/// 同 [`copy_dropped_file_to_dir_with_limit`]，支持显式指定目标原始文件名（DROP-P1-2：
/// 避免 `.part` 临时落盘名直接暴露给宿主机目标应用）。
pub fn copy_dropped_file_to_dir_named(
    file_path: &Path,
    dest_dir: &Path,
    original_filename: Option<&str>,
    max_suffix: u32,
) -> Result<PathBuf, String> {
    let meta = fs::symlink_metadata(file_path)
        .map_err(|e| format!("读取拖入文件元数据失败 ({}): {e}", file_path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "仅允许投递常规文件（拒绝符号链接或目录）：{}",
            file_path.display()
        ));
    }
    ensure_non_symlink_directory(dest_dir)?;

    let mut src_opts = OpenOptions::new();
    src_opts.read(true);
    #[cfg(unix)]
    src_opts.custom_flags(libc::O_NOFOLLOW);
    let mut src_file = src_opts
        .open(file_path)
        .map_err(|e| format!("安全打开拖入源文件失败 ({}): {e}", file_path.display()))?;

    let safe_name = match original_filename.map(str::trim).filter(|s| !s.is_empty()) {
        Some(orig) => sanitize_dropped_filename(Path::new(orig)),
        None => sanitize_dropped_filename(file_path),
    };
    for idx in 0..=max_suffix {
        let candidate = candidate_drop_path(dest_dir, &safe_name, idx);
        let mut dst_opts = OpenOptions::new();
        dst_opts.write(true).create_new(true);
        #[cfg(unix)]
        dst_opts.custom_flags(libc::O_NOFOLLOW);
        match dst_opts.open(&candidate) {
            Ok(mut dst_file) => {
                if let Err(err) =
                    io::copy(&mut src_file, &mut dst_file).and_then(|_| dst_file.flush())
                {
                    drop(dst_file);
                    let _ = fs::remove_file(&candidate);
                    return Err(format!(
                        "复制拖入文件到接收目录失败 ({} -> {}): {err}",
                        file_path.display(),
                        candidate.display()
                    ));
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            #[cfg(unix)]
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => continue,
            Err(err) => {
                return Err(format!(
                    "原子创建拖入目标文件失败 ({}): {err}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "拖入接收目录重名数量已达上限 ({max_suffix})，拒绝覆盖既有文件: {safe_name}"
    ))
}

#[cfg(target_os = "macos")]
fn resolve_bundle_id_for_window(window_id: u32) -> Option<String> {
    let win = ax_lookup::cg_window_info_single(window_id)?;
    let apps = catalog::snapshot_running_apps();
    apps.into_iter()
        .find(|app| app.pid == win.owner_pid && !app.bundle_id.is_empty())
        .map(|app| app.bundle_id)
}

#[cfg(target_os = "macos")]
fn convert_drag_out_file(ev: rc_input_macos::WindowDragOutFile) -> WindowDragOutEvent {
    let app_id = resolve_bundle_id_for_window(ev.window_id).unwrap_or_default();
    WindowDragOutEvent {
        window_id: ev.window_id,
        app_id,
        file_path: ev.file_path,
        filename: ev.filename,
        total_bytes: ev.total_bytes,
        x: ev.x,
        y: ev.y,
    }
}

#[cfg(target_os = "macos")]
struct MacosSilentInputRouterAdapter {
    inner: rc_input_macos::MacosWindowInputRouter,
}

#[cfg(target_os = "macos")]
impl WindowSilentInputRouter for MacosSilentInputRouterAdapter {
    fn inject_window_input(
        &mut self,
        window_id: u32,
        event: rc_input::InputEvent,
    ) -> Result<(), String> {
        self.inner.inject_window_input(window_id, event)
    }

    fn inject_window_unicode_text(&mut self, window_id: u32, text: &str) -> Result<(), String> {
        self.inner.inject_window_unicode_text(window_id, text)
    }

    fn release_all_held_inputs(&mut self, window_id: Option<u32>) {
        if window_id.is_none() {
            let _ = crate::window_mode::window_ops::bump_close_queue_generation();
        }
        self.inner.release_all_held_inputs(window_id);
    }

    fn poll_drag_out_events(&mut self) -> Vec<WindowDragOutEvent> {
        self.inner
            .poll_drag_out_events()
            .into_iter()
            .map(convert_drag_out_file)
            .collect()
    }

    fn set_content_inset(&mut self, window_id: u32, left: f64, top: f64, right: f64, bottom: f64) {
        self.inner.set_content_inset(
            window_id,
            rc_input_macos::WindowContentInset::new(left, top, right, bottom),
        );
    }

    fn set_virtual_display_id(&mut self, display_id: Option<u32>) {
        self.inner.set_virtual_display_id(display_id);
    }

    fn remove_window_state(&mut self, window_id: u32) {
        self.inner.remove_window_state(window_id);
    }

    fn set_watched_windows(&mut self, window_ids: &[u32]) {
        self.inner.set_watched_windows(window_ids);
    }

    fn sync_lock_state(
        &mut self,
        caps_lock: Option<bool>,
        _num_lock: Option<bool>,
        _scroll_lock: Option<bool>,
        apply_hardware: bool,
    ) -> Result<(), String> {
        self.inner.sync_lock_state(caps_lock, apply_hardware);
        Ok(())
    }
}

/// 构造 macOS 默认窗口静默输入路由器（接入 `rc-input-macos`）。
#[must_use]
pub fn create_default_window_input_router() -> Option<Box<dyn WindowSilentInputRouter>> {
    #[cfg(target_os = "macos")]
    {
        match rc_input_macos::MacosWindowInputRouter::new() {
            Ok(inner) => Some(Box::new(MacosSilentInputRouterAdapter { inner })),
            Err(err) => {
                tracing::warn!("创建 MacosWindowInputRouter 失败: {err}");
                None
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 构造 macOS 默认独立拖出监听器（P0-4：严格返回 `None`）。
///
/// 拖出检测唯一收口于 [`create_default_window_input_router`] 内部的 `MacosDragOutMonitor`，
/// 仅在远端对受控共享窗口发起左键拖拽（`active_drag.is_some()`）时读取系统拖拽板，
/// 彻底杜绝双监视器重复传输与宿主机本地拖拽隐私文件外泄。
#[must_use]
pub fn create_default_drag_out_monitor() -> Option<Box<dyn WindowDragOutMonitor>> {
    None
}

/// 将拖入文件安全复制到持久接收目录，并在后台线程非阻塞投递给目标窗口所属应用。
pub fn deliver_dropped_file_to_window(
    window_id: u32,
    _x: i32,
    _y: i32,
    file_path: &Path,
) -> Result<(), String> {
    deliver_dropped_file_inner(window_id, file_path, None)
}

/// 将拖入临时文件以真实原始文件名（经 [`sanitize_dropped_filename`] 清洗）安全复制到持久接收目录，
/// 并在后台线程非阻塞投递给目标窗口所属应用（DROP-P1-2，避免 `.part` 临时文件名暴露给宿主应用）。
pub fn deliver_dropped_file_to_window_named(
    window_id: u32,
    _x: f32,
    _y: f32,
    temp_path: &Path,
    original_filename: &str,
) -> Result<(), String> {
    deliver_dropped_file_inner(window_id, temp_path, Some(original_filename))
}

fn deliver_dropped_file_inner(
    window_id: u32,
    file_path: &Path,
    original_filename: Option<&str>,
) -> Result<(), String> {
    let dest_dir = default_drop_receive_dir();
    let dest_path = copy_dropped_file_to_dir_named(file_path, &dest_dir, original_filename, 9999)?;

    #[cfg(target_os = "macos")]
    {
        let bundle_id = resolve_bundle_id_for_window(window_id)
            .filter(|b| !b.is_empty() && !b.starts_with('-'));
        let _ = std::thread::Builder::new()
            .name(format!("rc-drop-deliver-{window_id}"))
            .spawn(move || {
                let mut cmd = std::process::Command::new("/usr/bin/open");
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Some(ref bid) = bundle_id {
                    cmd.arg("-b").arg(bid).arg("--").arg(&dest_path);
                } else {
                    cmd.arg("-R").arg("--").arg(&dest_path);
                }
                match cmd.status() {
                    Ok(st) if st.success() => {}
                    Ok(_) | Err(_) if bundle_id.is_some() => {
                        // 目标应用不接受直接 open 文档时，安全降级在 Finder 中高亮展示该文件。
                        let _ = std::process::Command::new("/usr/bin/open")
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .arg("-R")
                            .arg("--")
                            .arg(&dest_path)
                            .status();
                    }
                    Ok(_) | Err(_) => {}
                }
            });
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window_id, dest_path);
        Ok(())
    }
}
