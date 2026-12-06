//! 线程安全的 macOS 拖拽粘贴板（`Apple CFPasteboard drag`）文件拖出监听器。
//!
//! 本模块遵循红队 M-P0-5 硬规：**严禁在后台线程调用 AppKit `NSPasteboard`**，
//! 参照 `rc-clipboard-macos` 采用纯线程安全 CarbonCore / HIServices Pasteboard C API：
//! `PasteboardCreate("Apple CFPasteboard drag")` + `PasteboardSynchronize` +
//! `PasteboardCopyItemFlavorData("public.file-url")`（并支持纯字节 `"public.png"` 兜底）。
//!
//! 拖拽粘贴板检测机制参考自 MIT 协议开源项目
//! [onekb/OpenUU](https://github.com/onekb/OpenUU)（`InputInjector.swift`,
//! `Copyright (c) 2026 onekb`）。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::{HashSet, VecDeque};
use std::ffi::{c_ulong, c_void};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use core_foundation::base::{CFIndex, CFRelease, CFTypeRef, TCFType};
use core_foundation::data::{CFData, CFDataRef};
use core_foundation::string::{CFString, CFStringRef};

use crate::error::InputError;

/// macOS 系统拖拽粘贴板名称（等价 `NSDragPboard` / `NSPasteboard.Name.drag`）。
const DRAG_PASTEBOARD_NAME: &str = "Apple CFPasteboard drag";

/// 本地文件 URL UTI（等价 `kUTTypeFileURL` / `UTType.fileURL`）。
const FILE_URL_FLAVOR_UTI: &str = "public.file-url";

/// 原始 PNG 图像 UTI（等价 `kUTTypePNG`；供部分应用仅写原始图像字节时兜底）。
const PNG_IMAGE_FLAVOR_UTI: &str = "public.png";

/// `PasteboardSynchronize` 返回标志：全局粘贴板自上次同步后被修改。
const K_PASTEBOARD_MODIFIED: u32 = 1 << 0;

/// `Pasteboard.h` 错误码：条目下标不存在。
const BAD_PASTEBOARD_INDEX_ERR: i32 = -25131;
/// `Pasteboard.h` 错误码：条目引用不存在。
const BAD_PASTEBOARD_ITEM_ERR: i32 = -25132;
/// `Pasteboard.h` 错误码：条目不含所请求 flavor。
const BAD_PASTEBOARD_FLAVOR_ERR: i32 = -25133;

/// 单次拖出允许的普通文件最大字节数（512 MiB，与 `rc-tools` `MAX_WINDOW_DROP_FILE_BYTES` 对齐）。
pub const MAX_DRAG_OUT_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// 原始 PNG 拖出落盘兜底的最大字节数（32 MiB）。
const MAX_DRAG_OUT_PNG_BYTES: usize = 32 * 1024 * 1024;

/// 进程内唯一临时 PNG 序号，配合 `create_new(true)` 彻底杜绝同名碰撞。
static NEXT_TEMP_PNG_SEQ: AtomicU64 = AtomicU64::new(1);

type PasteboardRef = *mut c_void;
type PasteboardItemID = *mut c_void;
type OSStatus = i32;
type PasteboardSyncFlags = u32;
type ItemCount = c_ulong;

mod raw {
    use super::*;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub(super) fn PasteboardCreate(
            in_name: CFStringRef,
            out_pasteboard: *mut PasteboardRef,
        ) -> OSStatus;

        pub(super) fn PasteboardSynchronize(in_pasteboard: PasteboardRef) -> PasteboardSyncFlags;

        pub(super) fn PasteboardGetItemCount(
            in_pasteboard: PasteboardRef,
            out_item_count: *mut ItemCount,
        ) -> OSStatus;

        pub(super) fn PasteboardGetItemIdentifier(
            in_pasteboard: PasteboardRef,
            in_index: CFIndex,
            out_item: *mut PasteboardItemID,
        ) -> OSStatus;

        pub(super) fn PasteboardCopyItemFlavorData(
            in_pasteboard: PasteboardRef,
            in_item: PasteboardItemID,
            in_flavor_type: CFStringRef,
            out_data: *mut CFDataRef,
        ) -> OSStatus;
    }
}

/// 被控端从系统拖拽粘贴板检测到的远端窗口文件拖出条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowDragOutFile {
    /// 触发拖出的源共享窗口 ID（`0` 表示由独立监听器在未绑定特定窗时观测到）。
    pub window_id: u32,
    /// 宿主机本地源文件路径。
    pub file_path: PathBuf,
    /// 规范化单段文件名。
    pub filename: String,
    /// 源文件字节大小。
    pub total_bytes: u64,
    /// 拖拽起始或观测时的窗口内 X 坐标（逻辑点）。
    pub x: i32,
    /// 拖拽起始或观测时的窗口内 Y 坐标（逻辑点）。
    pub y: i32,
}

/// 将 `file://...` URI 字符串解析为本地文件系统 [`PathBuf`]。
///
/// 支持 `file:///path`、`file://localhost/path`、UTF-8 百分号编码（如中文路径与空格），
/// 自动剔除 `?query` 与 `#fragment` 后缀；非 `file://` 协议或非法百分号序列返回 `None`。
pub fn parse_file_url_to_path(raw_url: &str) -> Option<PathBuf> {
    let trimmed = raw_url.trim().trim_end_matches('\0');
    let rest = trimmed
        .strip_prefix("file://localhost")
        .or_else(|| trimmed.strip_prefix("file://"))?;
    let path_part = rest.split(['?', '#']).next().unwrap_or(rest);
    if !path_part.starts_with('/') {
        return None;
    }
    let decoded = percent_decode_utf8(path_part)?;
    if decoded.is_empty() || decoded.contains('\0') {
        return None;
    }
    Some(PathBuf::from(decoded))
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 校验候选本地文件路径是否为允许拖出的常规非空文件（`0 < size <= 512 MiB`），
/// 返回 `(canonical_or_raw_path, filename, total_bytes)`。
pub fn validate_drag_out_file_path(path: &Path) -> Option<(PathBuf, String, u64)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();
    if size == 0 || size > MAX_DRAG_OUT_FILE_BYTES {
        return None;
    }
    let filename = path.file_name()?.to_str()?.trim();
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0')
    {
        return None;
    }
    Some((path.to_path_buf(), filename.to_string(), size))
}

/// 基于 CarbonCore Pasteboard C API 的线程安全远端文件拖出监听器。
///
/// 可在任意后台线程安全构造、同步与轮询，完全不触碰 AppKit `NSPasteboard`。
/// 严格遵循隐私边界（P0-4）：仅当远端在受控共享窗口内发起左键拖拽（`active_drag.is_some()`）时
/// 才读取系统拖拽粘贴板，绝不被动窃取宿主机本地拖拽文件；原始 PNG 兜底在后台线程异步写唯一
/// `create_new` + `O_NOFOLLOW` 临时文件并在会话结束时自动清理（P1-7）。
pub struct MacosDragOutMonitor {
    pb: PasteboardRef,
    file_url_flavor: CFString,
    png_flavor: CFString,
    watched_windows: HashSet<u32>,
    active_drag: Option<(u32, i32, i32)>,
    emitted_for_current_drag: bool,
    stopped: Arc<AtomicBool>,
    pending: VecDeque<WindowDragOutFile>,
    png_done_tx: mpsc::Sender<WindowDragOutFile>,
    png_done_rx: mpsc::Receiver<WindowDragOutFile>,
    created_temp_pngs: Arc<Mutex<Vec<PathBuf>>>,
}

// SAFETY: `PasteboardRef` 是 CoreFoundation 引用计数对象（`CFRelease` 线程安全），
// `CFString` 为不可变 CoreFoundation 对象；`MacosDragOutMonitor` 仅通过 `&mut self`
// 串行访问，绝不共享引用，跨线程移交独占所有权是安全的。
unsafe impl Send for MacosDragOutMonitor {}

impl Drop for MacosDragOutMonitor {
    fn drop(&mut self) {
        self.stop();
        if !self.pb.is_null() {
            // SAFETY: `self.pb` 由 `PasteboardCreate` 按 CF_RETURNS_RETAINED 规则创建，
            // 且仅在 `Drop` 中释放一次，随后置空不再访问。
            unsafe {
                CFRelease(self.pb as CFTypeRef);
            }
            self.pb = ptr::null_mut();
        }
    }
}

impl MacosDragOutMonitor {
    /// 创建连接到系统拖拽粘贴板（`Apple CFPasteboard drag`）的线程安全监听器。
    pub fn new() -> Result<Self, InputError> {
        let _ = sweep_stale_dragout_temp_dirs(&std::env::temp_dir());

        let name = CFString::new(DRAG_PASTEBOARD_NAME);
        let mut pb: PasteboardRef = ptr::null_mut();
        // SAFETY: `name` 是有效的非空 `CFStringRef`；`pb` 指向已初始化的局部栈槽。
        let status = unsafe { raw::PasteboardCreate(name.as_concrete_TypeRef(), &mut pb) };
        if status != 0 || pb.is_null() {
            return Err(InputError::EventCreateFailed("drag_pasteboard"));
        }
        // 首次同步，将基线与当前全局拖拽粘贴板对齐，避免把历史残留拖拽误报为新拖出。
        // SAFETY: `pb` 是刚创建的有效非空 `PasteboardRef`。
        let _ = unsafe { raw::PasteboardSynchronize(pb) };

        let (png_done_tx, png_done_rx) = mpsc::channel();
        Ok(Self {
            pb,
            file_url_flavor: CFString::new(FILE_URL_FLAVOR_UTI),
            png_flavor: CFString::new(PNG_IMAGE_FLAVOR_UTI),
            watched_windows: HashSet::new(),
            active_drag: None,
            emitted_for_current_drag: false,
            stopped: Arc::new(AtomicBool::new(false)),
            pending: VecDeque::new(),
            png_done_tx,
            png_done_rx,
            created_temp_pngs: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// 更新允许触发拖出检测的共享窗口集合（空集合表示不按窗口过滤）。
    pub fn set_watched_windows(&mut self, window_ids: &[u32]) {
        self.watched_windows.clear();
        self.watched_windows.extend(window_ids.iter().copied());
    }

    /// 当前是否存在活跃的远端窗口拖拽会话。
    #[must_use]
    pub fn has_active_drag(&self) -> bool {
        self.active_drag.is_some()
    }

    /// 在远端左键按下（`mouseDown`）时刷新拖拽粘贴板基线并记录当前拖拽源窗口上下文。
    pub fn begin_drag(&mut self, window_id: u32, x: i32, y: i32) {
        if self.stopped.load(Ordering::Acquire) || self.pb.is_null() {
            return;
        }
        if !self.watched_windows.is_empty() && !self.watched_windows.contains(&window_id) {
            self.active_drag = None;
            self.emitted_for_current_drag = false;
            return;
        }
        // SAFETY: `self.pb` 非空有效，`&mut self` 保证串行调用。
        let _ = unsafe { raw::PasteboardSynchronize(self.pb) };
        self.active_drag = Some((window_id, x, y));
        self.emitted_for_current_drag = false;
    }

    /// 在远端鼠标拖拽（`mouseDragged`）期间检查拖拽粘贴板是否写入了新的本地文件或图像。
    ///
    /// 严格要求 `active_drag.is_some()`（已由远端在受控窗口内按下左键启动），绝不误捕宿主机本地拖拽。
    pub fn check_during_drag(&mut self, window_id: u32, x: i32, y: i32) -> Vec<WindowDragOutFile> {
        if self.stopped.load(Ordering::Acquire)
            || self.pb.is_null()
            || self.emitted_for_current_drag
            || self.active_drag.is_none()
        {
            return Vec::new();
        }
        if !self.watched_windows.is_empty() && !self.watched_windows.contains(&window_id) {
            return Vec::new();
        }
        self.active_drag = Some((window_id, x, y));
        let (found, queued_async_png) = self.sync_and_extract(window_id, x, y);
        if !found.is_empty() || queued_async_png {
            self.emitted_for_current_drag = true;
            self.pending.extend(found.iter().cloned());
        }
        found
    }

    /// 结束当前拖拽会话（`mouseUp` / `release_all_held_inputs` 时调用）。
    pub fn end_drag(&mut self) {
        self.active_drag = None;
        self.emitted_for_current_drag = false;
    }

    /// 非阻塞拉取新检测到的文件拖出事件。
    ///
    /// 严禁在 `active_drag.is_none()` 时轮询全局拖拽粘贴板，杜绝宿主机本地拖拽文件隐私外泄（P0-4）。
    pub fn poll_drag_out_events(&mut self) -> Vec<WindowDragOutFile> {
        if self.stopped.load(Ordering::Acquire) {
            return Vec::new();
        }
        while let Ok(png_file) = self.png_done_rx.try_recv() {
            self.pending.push_back(png_file);
        }
        if let Some((wid, x, y)) = self.active_drag {
            if !self.emitted_for_current_drag {
                let _ = self.check_during_drag(wid, x, y);
            }
        }
        self.pending.drain(..).collect()
    }

    /// 停止监听、清空缓存状态并清理本会话生成的临时拖拽 PNG 文件（幂等）。
    pub fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.active_drag = None;
        self.emitted_for_current_drag = false;
        self.pending.clear();
        while self.png_done_rx.try_recv().is_ok() {}
        let paths: Vec<PathBuf> = {
            let mut guard = self
                .created_temp_pngs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for path in paths {
            let _ = fs::remove_file(path);
        }
    }

    fn sync_and_extract(
        &mut self,
        window_id: u32,
        x: i32,
        y: i32,
    ) -> (Vec<WindowDragOutFile>, bool) {
        if self.pb.is_null() {
            return (Vec::new(), false);
        }
        // SAFETY: `self.pb` 非空有效，`&mut self` 保证串行访问。
        let flags = unsafe { raw::PasteboardSynchronize(self.pb) };
        if (flags & K_PASTEBOARD_MODIFIED) == 0 {
            return (Vec::new(), false);
        }

        let mut item_count: ItemCount = 0;
        // SAFETY: `self.pb` 有效，`item_count` 指向栈上可写内存。
        let status = unsafe { raw::PasteboardGetItemCount(self.pb, &mut item_count) };
        if status != 0 || item_count == 0 {
            return (Vec::new(), false);
        }

        let mut results = Vec::new();
        let mut seen_paths = HashSet::new();
        let count = item_count.min(64) as CFIndex;

        for idx in 1..=count {
            let mut item_id: PasteboardItemID = ptr::null_mut();
            // SAFETY: `self.pb` 有效，`idx` 在 `1..=item_count` 内，`item_id` 指向有效栈槽。
            let st = unsafe { raw::PasteboardGetItemIdentifier(self.pb, idx, &mut item_id) };
            if st == BAD_PASTEBOARD_INDEX_ERR || st == BAD_PASTEBOARD_ITEM_ERR || st != 0 {
                continue;
            }
            if let Some(bytes) = self.copy_flavor_bytes(item_id, &self.file_url_flavor) {
                if let Ok(url_str) = std::str::from_utf8(&bytes) {
                    if let Some(path) = parse_file_url_to_path(url_str) {
                        if let Some((valid_path, filename, total_bytes)) =
                            validate_drag_out_file_path(&path)
                        {
                            if seen_paths.insert(valid_path.clone()) {
                                results.push(WindowDragOutFile {
                                    window_id,
                                    file_path: valid_path,
                                    filename,
                                    total_bytes,
                                    x,
                                    y,
                                });
                            }
                        }
                    }
                }
            }
        }

        if !results.is_empty() {
            return (results, false);
        }

        // 兜底：部分应用（如图片气泡）仅向拖拽板写入原始 PNG 字节而非 file URL；
        // 交由独立短后台线程以 `create_new` + `O_NOFOLLOW` 异步落盘，绝不在媒体主循环同步写盘（P1-7）。
        for idx in 1..=count {
            let mut item_id: PasteboardItemID = ptr::null_mut();
            // SAFETY: `self.pb` 有效，`idx` 在 `1..=item_count` 内。
            let st = unsafe { raw::PasteboardGetItemIdentifier(self.pb, idx, &mut item_id) };
            if st != 0 {
                continue;
            }
            if let Some(png_bytes) = self.copy_flavor_bytes(item_id, &self.png_flavor) {
                if !png_bytes.is_empty() && png_bytes.len() <= MAX_DRAG_OUT_PNG_BYTES {
                    self.spawn_async_temp_png_write(png_bytes, window_id, x, y);
                    return (Vec::new(), true);
                }
            }
        }

        (results, false)
    }

    fn spawn_async_temp_png_write(&self, png_bytes: Vec<u8>, window_id: u32, x: i32, y: i32) {
        let tx = self.png_done_tx.clone();
        let stopped = Arc::clone(&self.stopped);
        let tracked = Arc::clone(&self.created_temp_pngs);
        let _ = thread::Builder::new()
            .name("rc-dragout-png-write".to_string())
            .spawn(move || {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let dir = temp_drag_png_dir();
                let Some(file) = write_unique_temp_drag_png(&dir, &png_bytes, window_id, x, y)
                else {
                    return;
                };
                if stopped.load(Ordering::Acquire) {
                    let _ = fs::remove_file(&file.file_path);
                    return;
                }
                {
                    let mut guard = tracked.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push(file.file_path.clone());
                }
                // 二次检查避免与 `stop()` 竞态遗留孤儿临时文件。
                if stopped.load(Ordering::Acquire) {
                    let mut guard = tracked.lock().unwrap_or_else(|e| e.into_inner());
                    guard.retain(|p| p != &file.file_path);
                    drop(guard);
                    let _ = fs::remove_file(&file.file_path);
                    return;
                }
                let _ = tx.send(file);
            });
    }

    fn copy_flavor_bytes(&self, item_id: PasteboardItemID, flavor: &CFString) -> Option<Vec<u8>> {
        let mut data_ref: CFDataRef = ptr::null();
        // SAFETY: `self.pb`、`item_id`、`flavor` 均有效，`data_ref` 接收 CF_RETURNS_RETAINED
        // 所有权指针，下方立即交由 `CFData::wrap_under_create_rule` RAII 释放。
        let status = unsafe {
            raw::PasteboardCopyItemFlavorData(
                self.pb,
                item_id,
                flavor.as_concrete_TypeRef(),
                &mut data_ref,
            )
        };
        if status == BAD_PASTEBOARD_FLAVOR_ERR || status != 0 || data_ref.is_null() {
            return None;
        }
        // SAFETY: `PasteboardCopyItemFlavorData` 按 Copy 规则返回拥有型非空 `CFDataRef`。
        let data = unsafe { CFData::wrap_under_create_rule(data_ref) };
        Some(data.bytes().to_vec())
    }
}

fn temp_drag_png_dir() -> PathBuf {
    std::env::temp_dir().join(format!("rc-dragout-{}", std::process::id()))
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: `kill(pid, 0)` 为 POSIX 进程存活探针，不发送真实信号。
    let rc = unsafe { libc::kill(raw_pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// 启动时清扫已退出进程遗留的 `$TMPDIR/rc-dragout-<dead_pid>/` 临时目录（绝不跟随符号链接）。
pub fn sweep_stale_dragout_temp_dirs(base_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(base_dir) else {
        return 0;
    };
    let my_pid = std::process::id();
    let mut swept = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(pid_str) = name_str.strip_prefix("rc-dragout-") else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid || is_pid_alive(pid) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            swept += 1;
        }
    }
    swept
}

/// 以 `create_new(true)` + `O_NOFOLLOW` 原子写入唯一临时 PNG 文件（供后台异步写盘线程与单测调用）。
pub(crate) fn write_unique_temp_drag_png(
    dir: &Path,
    png_bytes: &[u8],
    window_id: u32,
    x: i32,
    y: i32,
) -> Option<WindowDragOutFile> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_DRAG_OUT_PNG_BYTES {
        return None;
    }
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if !meta.file_type().is_dir() {
            return None;
        }
    } else {
        fs::create_dir_all(dir).ok()?;
        let meta = fs::symlink_metadata(dir).ok()?;
        if !meta.file_type().is_dir() {
            return None;
        }
    }
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = NEXT_TEMP_PNG_SEQ.fetch_add(1, Ordering::Relaxed);
        let filename = format!("image-{ts_ms}-{pid}-{seq}.png");
        let path = dir.join(&filename);
        let opened = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path);
        match opened {
            Ok(mut f) => {
                if f.write_all(png_bytes).is_err() || f.flush().is_err() {
                    drop(f);
                    let _ = fs::remove_file(&path);
                    return None;
                }
                return Some(WindowDragOutFile {
                    window_id,
                    file_path: path,
                    filename,
                    total_bytes: png_bytes.len() as u64,
                    x,
                    y,
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}
