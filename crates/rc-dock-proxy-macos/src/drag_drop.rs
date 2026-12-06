//! 窗口双向文件拖放状态机与路径工具（拖入过滤 + 0ms `NSFilePromiseProvider` 流式拖出 + 非激活 HUD）。
//!
//! 设计参考自 MIT 协议项目 OpenUU (`DragOutTransferCoordinator.swift`, `Copyright (c) 2026 onekb`)：
//! - 拖入校验：排除目录、弹窗、自拖自放与超过 `512 MiB` 的超大文件；
//! - 拖出判定：左键按住拖拽期间移出 `bounds.inset(2, 2)` 触发本地 `NSDraggingSession`；
//! - 流式拖出：小文件快路径直接交付，大文件 `< 1ms` 写 0 字节 `.downloading` 占位 + `minimalBookmark` 防移动 +
//!   完成原子替换与重名消歧 `name (2).ext` + `600ms` Finder 取消宽限期 + `180ms` 去抖非激活 HUD。

#![deny(unsafe_code)]

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 窗口拖入允许的单文件最大字节数：512 MiB。
pub const MAX_DRAG_IN_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// 触发拖出时相对窗口边界的内缩距离（点：`bounds.inset(2, 2)`）。
pub const DRAG_OUT_EDGE_INSET_PT: f64 = 2.0;

/// Finder `draggingSession:endedAtPoint:operation:` 报告空操作时的取消宽限期（毫秒）。
pub const FINDER_CANCEL_GRACE_MS: u64 = 600;

/// 拖出进度 HUD 首次显示的去抖延迟（毫秒，防止瞬时完成的小文件闪烁弹窗）。
pub const HUD_REVEAL_DEBOUNCE_MS: u64 = 180;

/// 失败条目在非激活进度 HUD 中短暂提示后自动移除的延迟（毫秒）。
pub const FAILED_HUD_DISMISS_MS: u64 = 3_000;

/// 清洗远端拖出文件名，严格仅保留安全单段 basename，彻底阻断路径穿越（Path Traversal）。
///
/// 规则：
/// - 剥离末尾斜杠后按 `/` 与 `\` 拆分，仅取最后一段；
/// - 过滤 `\0`、ASCII/Unicode 控制字符与残余路径分隔符；
/// - 剥离首尾空白与所有前导 `.`（拒绝 `.`、`..` 与隐藏文件逃逸）；
/// - 截断至最多 200 字符；若结果为空则回退 `"file.bin"`。
#[must_use]
pub fn sanitize_drop_filename(raw: &str) -> String {
    let trimmed_slashes = raw.trim_end_matches(['/', '\\']);
    let last_segment = trimmed_slashes.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = last_segment
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '/' | '\\' | '\0'))
        .collect();
    let no_dots = cleaned.trim().trim_start_matches('.').trim();
    if no_dots.is_empty() || no_dots == "." || no_dots == ".." {
        return "file.bin".to_string();
    }
    let bounded: String = no_dots.chars().take(200).collect();
    let final_name = bounded.trim().trim_start_matches('.').trim();
    if final_name.is_empty() || final_name == "." || final_name == ".." {
        "file.bin".to_string()
    } else {
        final_name.to_string()
    }
}

/// 单个远端拖出文件的元数据描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DragOutItemDescriptor {
    /// 传输唯一 ID。
    pub blob_id: u64,
    /// 文件名。
    pub filename: String,
    /// 总字节数。
    pub total_bytes: u64,
}

/// 拖出传输生命周期阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragOutPhase {
    /// 正在流式接收中。
    Transferring,
    /// 已接收完成并落盘到临时收件目录。
    Completed,
    /// 传输失败。
    Failed,
    /// 已被用户或会话取消。
    Cancelled,
}

/// 单条拖出传输记录（驱动占位替换与非激活进度 HUD）。
#[derive(Debug, Clone)]
pub struct TransferRecord {
    /// 传输唯一 ID。
    pub blob_id: u64,
    /// 清洗后的展示文件名。
    pub filename: String,
    /// 已接收字节数。
    pub received_bytes: u64,
    /// 总字节数。
    pub total_bytes: u64,
    /// 指数平滑后的实时速率（字节/秒）。
    pub speed_bytes_per_sec: f64,
    /// 开始时间戳（毫秒）。
    pub started_at_ms: u64,
    /// 上次速率采样时间戳（毫秒）。
    pub last_sample_ms: u64,
    /// 上次速率采样字节数。
    pub last_sample_bytes: u64,
    /// 当前传输阶段。
    pub phase: DragOutPhase,
    /// 已完成收件临时文件路径。
    pub inbox_completed_path: Option<PathBuf>,
    /// 用户落盘到 Finder/桌面的 `.downloading` 占位文件路径。
    pub placeholder_path: Option<PathBuf>,
    /// 占位文件的 macOS `minimalBookmark` 二进制数据（即使用户移动/重命名占位文件仍可精准替换）。
    pub placeholder_bookmark: Option<Vec<u8>>,
    /// 是否已被窗口边界拖出认领。
    pub is_claimed_by_drag_out: bool,
    /// 是否应在非激活悬浮 HUD 中展示。
    pub show_in_hud: bool,
    /// 与后台占位替换任务共享的原子取消令牌（取消/失败/全量清理时置位）。
    pub cancel_token: Arc<AtomicBool>,
}

/// 已触发后台原子替换的占位任务载荷（移交 `inbox_path` 所有权并携带共享取消令牌）。
#[derive(Debug, Clone)]
pub struct PendingPlaceholderSwap {
    /// 原始 `.downloading` 占位文件路径。
    pub placeholder_path: Option<PathBuf>,
    /// 可选 macOS `minimalBookmark`。
    pub placeholder_bookmark: Option<Vec<u8>>,
    /// 已从 `TransferRecord.inbox_completed_path` 摘除并移交后台任务独占的收件临时文件路径。
    pub inbox_path: PathBuf,
    /// 清洗后的目标文件名。
    pub filename: String,
    /// 与状态机记录共享的原子取消令牌。
    pub cancel_token: Arc<AtomicBool>,
}

/// 过滤合法的拖入本地文件路径：拒绝弹窗、自拖自放、目录、不存在文件及超 `512 MiB` 文件。
#[must_use]
pub fn filter_valid_drag_in_paths(
    paths: &[PathBuf],
    is_floating_popover: bool,
    is_self_drag: bool,
) -> Vec<PathBuf> {
    if is_floating_popover || is_self_drag {
        return Vec::new();
    }
    paths
        .iter()
        .filter(|path| {
            let Ok(meta) = std::fs::metadata(path) else {
                return false;
            };
            meta.is_file() && meta.len() <= MAX_DRAG_IN_FILE_BYTES
        })
        .cloned()
        .collect()
}

/// 判断拖拽光标是否已移出 `bounds.inset(2, 2)` 触发原生本地拖出。
#[must_use]
pub fn should_trigger_drag_out(local_x: f64, local_y: f64, width: f64, height: f64) -> bool {
    if width <= DRAG_OUT_EDGE_INSET_PT * 2.0 || height <= DRAG_OUT_EDGE_INSET_PT * 2.0 {
        return true;
    }
    let min_x = DRAG_OUT_EDGE_INSET_PT;
    let max_x = width - DRAG_OUT_EDGE_INSET_PT;
    let min_y = DRAG_OUT_EDGE_INSET_PT;
    let max_y = height - DRAG_OUT_EDGE_INSET_PT;
    local_x < min_x || local_x > max_x || local_y < min_y || local_y > max_y
}

/// 使用 `symlink_metadata` 检查路径槽位是否已被占用（含悬空符号链接，绝不跟随符号链接）。
fn path_entry_occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// 生成按重名消歧顺序排列的候选文件名列表（`name.ext`、`name (2).ext`..`name (999).ext`）。
fn candidate_destination_path(dir: &Path, clean: &str, idx: u32) -> PathBuf {
    if idx == 1 {
        return dir.join(clean);
    }
    let path_obj = Path::new(clean);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(clean);
    let ext = path_obj.extension().and_then(|e| e.to_str());
    let next = match ext {
        Some(e) if !e.is_empty() => format!("{stem} ({idx}).{e}"),
        _ => format!("{stem} ({idx})"),
    };
    dir.join(next)
}

/// 在目标目录下生成不重名的最终文件路径（冲突或悬空符号链接时按 `name (2).ext`、`name (3).ext` 递增消歧）。
#[must_use]
pub fn resolve_unique_destination(dir: &Path, preferred_name: &str) -> PathBuf {
    let clean = sanitize_drop_filename(preferred_name);
    for idx in 1..=999 {
        let candidate = candidate_destination_path(dir, &clean, idx);
        if !path_entry_occupied(&candidate) {
            return candidate;
        }
    }
    dir.join(format!("{}-{clean}", uuid::Uuid::new_v4()))
}

fn is_real_non_symlink_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn remove_file_if_not_dir(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.is_dir() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 使用 `O_NOFOLLOW` + `create_new` 安全创建 0 字节 `.downloading` 占位文件（绝不跟随符号链接）。
pub fn create_placeholder_file_safely(dest_path: &Path) -> io::Result<()> {
    if let Some(parent) = dest_path.parent() {
        if !is_real_non_symlink_dir(parent) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to create placeholder in missing or symlink dir",
            ));
        }
    }
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dest_path)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(dest_path)?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to reuse symlink or non-regular placeholder path",
                ));
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// 在 `NSFilePromiseProvider` 快路径 1（文件在查询文件名之前已全部到达）中将 `inbox_file` 安全交付至 `dest_path`：
/// - 全程使用 `symlink_metadata`、`O_NOFOLLOW` 与 `create_new(true)`，绝不跟随符号链接；
/// - 若 `dest_path` 为符号链接、目录、非空已有文件或出现并发竞争，自动回退 [`atomic_swap_placeholder`] 避免覆盖与跟随；
/// - **仅在链接或拷贝成功后**才删除 `inbox_file`，任何失败均保留 `inbox_file` 不丢失用户数据。
pub fn deliver_promise_file_safely(
    inbox_file: &Path,
    dest_path: &Path,
    fallback_name: &str,
    fallback_dir: &Path,
) -> io::Result<PathBuf> {
    let inbox_meta = std::fs::symlink_metadata(inbox_file)?;
    if inbox_meta.file_type().is_symlink() || !inbox_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to deliver non-regular or symlink inbox file",
        ));
    }

    let Some(parent) = dest_path
        .parent()
        .filter(|dir| is_real_non_symlink_dir(dir))
    else {
        return atomic_swap_placeholder(None, inbox_file, fallback_name, fallback_dir);
    };

    match std::fs::symlink_metadata(dest_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 0 {
                return atomic_swap_placeholder(None, inbox_file, fallback_name, parent);
            }
            std::fs::remove_file(dest_path)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    match std::fs::hard_link(inbox_file, dest_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(inbox_file);
            Ok(dest_path.to_path_buf())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            atomic_swap_placeholder(None, inbox_file, fallback_name, parent)
        }
        Err(_) => {
            let mut dst = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(dest_path)
            {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    return atomic_swap_placeholder(None, inbox_file, fallback_name, parent);
                }
                Err(e) => return Err(e),
            };
            let mut src = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(inbox_file)?;
            if let Err(copy_err) = io::copy(&mut src, &mut dst) {
                drop(dst);
                remove_file_if_not_dir(dest_path);
                return Err(copy_err);
            }
            drop(dst);
            let _ = std::fs::remove_file(inbox_file);
            Ok(dest_path.to_path_buf())
        }
    }
}

/// 在后台线程中执行可取消的占位文件原子替换：
/// - 替换前检查 `cancel_token`：若已取消则立即清理占位与 `inbox_path` 并返回 `Ok(None)`；
/// - 执行 [`atomic_swap_placeholder`]；
/// - 替换后再次检查 `cancel_token`：若替换期间发生取消则立即移除刚刚生成的 `final_path` 与残留 `inbox_path`。
pub fn execute_cancellable_placeholder_swap(
    resolved_placeholder: Option<&Path>,
    inbox_path: &Path,
    filename: &str,
    fallback_dir: &Path,
    cancel_token: &AtomicBool,
) -> io::Result<Option<PathBuf>> {
    if cancel_token.load(Ordering::Acquire) {
        if let Some(p) = resolved_placeholder {
            remove_file_if_not_dir(p);
        }
        remove_file_if_not_dir(inbox_path);
        return Ok(None);
    }
    match atomic_swap_placeholder(resolved_placeholder, inbox_path, filename, fallback_dir) {
        Ok(final_path) => {
            if cancel_token.load(Ordering::Acquire) {
                remove_file_if_not_dir(&final_path);
                remove_file_if_not_dir(inbox_path);
                return Ok(None);
            }
            Ok(Some(final_path))
        }
        Err(err) => {
            if cancel_token.load(Ordering::Acquire) {
                if let Some(p) = resolved_placeholder {
                    remove_file_if_not_dir(p);
                }
                remove_file_if_not_dir(inbox_path);
                return Ok(None);
            }
            Err(err)
        }
    }
}

/// 将已完成的临时文件安全原子落盘到占位文件所在目录（全程 `symlink_metadata` + `O_NOFOLLOW` + `create_new`，
/// 绝不跟随符号链接，自动删除 `.downloading` 占位与防重名覆盖）。
pub fn atomic_swap_placeholder(
    placeholder_path: Option<&Path>,
    inbox_file: &Path,
    preferred_name: &str,
    fallback_dir: &Path,
) -> io::Result<PathBuf> {
    let inbox_meta = std::fs::symlink_metadata(inbox_file)?;
    if inbox_meta.file_type().is_symlink() || !inbox_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to swap non-regular or symlink inbox file",
        ));
    }

    let target_dir = placeholder_path
        .and_then(Path::parent)
        .filter(|dir| is_real_non_symlink_dir(dir))
        .unwrap_or(fallback_dir);

    if !is_real_non_symlink_dir(target_dir) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to swap into missing or symlink target dir: {}",
                target_dir.display()
            ),
        ));
    }

    if let Some(p) = placeholder_path {
        if let Ok(meta) = std::fs::symlink_metadata(p) {
            if !meta.is_dir() {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    let clean = sanitize_drop_filename(preferred_name);
    for attempt in 1..=1000u32 {
        let final_path = if attempt <= 999 {
            candidate_destination_path(target_dir, &clean, attempt)
        } else {
            target_dir.join(format!("{}-{clean}", uuid::Uuid::new_v4()))
        };
        if path_entry_occupied(&final_path) {
            continue;
        }
        // 同卷快路径：`hard_link` 原子独占创建新目录项，既零拷贝又绝不覆盖已有文件或跟随符号链接。
        match std::fs::hard_link(inbox_file, &final_path) {
            Ok(()) => {
                let _ = std::fs::remove_file(inbox_file);
                return Ok(final_path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // 跨卷回退：严格使用 `create_new(true)` + `O_NOFOLLOW` 双端防符号链接写穿。
                let mut dst = match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&final_path)
                {
                    Ok(f) => f,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                };
                let mut src = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(inbox_file)?;
                if let Err(copy_err) = io::copy(&mut src, &mut dst) {
                    drop(dst);
                    let _ = std::fs::remove_file(&final_path);
                    return Err(copy_err);
                }
                drop(dst);
                let _ = std::fs::remove_file(inbox_file);
                return Ok(final_path);
            }
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique destination without collision",
    ))
}

/// 失败或取消拖出后需由平台运行时补充清理的本地文件与 bookmark 目标。
pub type DragOutCleanupTargets = (Option<PathBuf>, Option<Vec<u8>>, Option<PathBuf>);

/// 纯 Rust 拖出传输协调状态机（可离线确定性单测，同时被 macOS AppKit 运行时驱动）。
#[derive(Debug, Default)]
pub struct DragOutCoordinatorState {
    records: HashMap<u64, TransferRecord>,
    ordered_hud_ids: Vec<u64>,
}

impl DragOutCoordinatorState {
    /// 新建空状态机。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一条新开始的远端拖出传输。
    pub fn register_started(
        &mut self,
        blob_id: u64,
        filename: &str,
        total_bytes: u64,
        now_ms: u64,
    ) -> DragOutItemDescriptor {
        let clean_name = sanitize_drop_filename(filename);
        self.records
            .entry(blob_id)
            .or_insert_with(|| TransferRecord {
                blob_id,
                filename: clean_name.clone(),
                received_bytes: 0,
                total_bytes,
                speed_bytes_per_sec: 0.0,
                started_at_ms: now_ms,
                last_sample_ms: now_ms,
                last_sample_bytes: 0,
                phase: DragOutPhase::Transferring,
                inbox_completed_path: None,
                placeholder_path: None,
                placeholder_bookmark: None,
                is_claimed_by_drag_out: false,
                show_in_hud: false,
                cancel_token: Arc::new(AtomicBool::new(false)),
            });
        DragOutItemDescriptor {
            blob_id,
            filename: clean_name,
            total_bytes,
        }
    }

    /// 标记传输已被本地拖拽会话认领。
    pub fn claim_for_drag_out(&mut self, blob_id: u64) -> Option<&TransferRecord> {
        let rec = self.records.get_mut(&blob_id)?;
        if matches!(rec.phase, DragOutPhase::Cancelled | DragOutPhase::Failed) {
            return None;
        }
        rec.is_claimed_by_drag_out = true;
        Some(rec)
    }

    /// 更新传输进度与指数平滑速率。
    pub fn update_progress(
        &mut self,
        blob_id: u64,
        received_bytes: u64,
        total_bytes: u64,
        now_ms: u64,
    ) {
        let Some(rec) = self.records.get_mut(&blob_id) else {
            return;
        };
        if rec.phase != DragOutPhase::Transferring {
            return;
        }
        let dt_ms = now_ms.saturating_sub(rec.last_sample_ms);
        if dt_ms >= 80 && received_bytes >= rec.last_sample_bytes {
            let delta_bytes = (received_bytes - rec.last_sample_bytes) as f64;
            let instant_speed = delta_bytes / ((dt_ms as f64) / 1000.0);
            rec.speed_bytes_per_sec = if rec.speed_bytes_per_sec > 0.0 {
                rec.speed_bytes_per_sec * 0.65 + instant_speed * 0.35
            } else {
                instant_speed
            };
            rec.last_sample_ms = now_ms;
            rec.last_sample_bytes = received_bytes;
        }
        rec.received_bytes = received_bytes;
        if total_bytes > 0 {
            rec.total_bytes = total_bytes;
        }
        if rec.is_claimed_by_drag_out
            && now_ms.saturating_sub(rec.started_at_ms) >= HUD_REVEAL_DEBOUNCE_MS
        {
            rec.show_in_hud = true;
            if !self.ordered_hud_ids.contains(&blob_id) {
                self.ordered_hud_ids.push(blob_id);
            }
        }
    }

    /// 判定在当前时刻是否满足 `180ms` HUD 去抖显示门槛。
    #[must_use]
    pub fn should_reveal_hud(&self, blob_id: u64, now_ms: u64) -> bool {
        self.records.get(&blob_id).is_some_and(|rec| {
            rec.phase == DragOutPhase::Transferring
                && rec.is_claimed_by_drag_out
                && now_ms.saturating_sub(rec.started_at_ms) >= HUD_REVEAL_DEBOUNCE_MS
        })
    }

    /// 将 `.downloading` 占位路径与可选 `minimalBookmark` 绑定到记录上；若文件已完成则返回 `(inbox, filename)` 供立即原子替换。
    pub fn attach_placeholder(
        &mut self,
        blob_id: u64,
        placeholder_path: PathBuf,
        bookmark: Option<Vec<u8>>,
    ) -> Option<(PathBuf, String)> {
        let rec = self.records.get_mut(&blob_id)?;
        if matches!(rec.phase, DragOutPhase::Cancelled | DragOutPhase::Failed) {
            let _ = std::fs::remove_file(&placeholder_path);
            return None;
        }
        rec.placeholder_path = Some(placeholder_path);
        rec.placeholder_bookmark = bookmark;
        rec.show_in_hud = true;
        if !self.ordered_hud_ids.contains(&blob_id) {
            self.ordered_hud_ids.push(blob_id);
        }
        if rec.phase == DragOutPhase::Completed {
            rec.inbox_completed_path
                .clone()
                .map(|inbox| (inbox, rec.filename.clone()))
        } else {
            None
        }
    }

    /// 标记传输接收完成；若已挂有 `.downloading` 占位文件则摘除并移交 `inbox_completed_path` 与共享
    /// `cancel_token`，返回 [`PendingPlaceholderSwap`] 供调用方安全卸载至后台线程执行原子替换。
    pub fn mark_completed(
        &mut self,
        blob_id: u64,
        inbox_path: PathBuf,
        total_bytes: u64,
        now_ms: u64,
    ) -> Option<PendingPlaceholderSwap> {
        let fallback_name = sanitize_drop_filename(
            inbox_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file.bin"),
        );
        let rec = self
            .records
            .entry(blob_id)
            .or_insert_with(|| TransferRecord {
                blob_id,
                filename: fallback_name,
                received_bytes: total_bytes,
                total_bytes,
                speed_bytes_per_sec: 0.0,
                started_at_ms: now_ms,
                last_sample_ms: now_ms,
                last_sample_bytes: total_bytes,
                phase: DragOutPhase::Completed,
                inbox_completed_path: Some(inbox_path.clone()),
                placeholder_path: None,
                placeholder_bookmark: None,
                is_claimed_by_drag_out: false,
                show_in_hud: false,
                cancel_token: Arc::new(AtomicBool::new(false)),
            });
        if rec.phase == DragOutPhase::Cancelled || rec.cancel_token.load(Ordering::Acquire) {
            remove_file_if_not_dir(&inbox_path);
            self.remove_record(blob_id);
            return None;
        }
        rec.phase = DragOutPhase::Completed;
        rec.total_bytes = rec.total_bytes.max(total_bytes);
        rec.received_bytes = rec.total_bytes;

        if rec.placeholder_path.is_some() || rec.placeholder_bookmark.is_some() {
            let placeholder_path = rec.placeholder_path.take();
            let placeholder_bookmark = rec.placeholder_bookmark.take();
            // 显式清空记录中的 `inbox_completed_path`，避免并发取消与后台替换线程竞争删盘。
            rec.inbox_completed_path = None;
            let filename = rec.filename.clone();
            let cancel_token = Arc::clone(&rec.cancel_token);
            return Some(PendingPlaceholderSwap {
                placeholder_path,
                placeholder_bookmark,
                inbox_path,
                filename,
                cancel_token,
            });
        }
        rec.inbox_completed_path = Some(inbox_path);
        None
    }

    /// 标记传输失败，置位共享取消令牌、清理原始占位与 `inbox_completed_path`，并返回 `(placeholder_path, bookmark, inbox_path)`
    /// 供 macOS 运行时额外通过 `minimalBookmark` 清理用户移动后的占位文件。
    pub fn mark_failed(&mut self, blob_id: u64) -> Option<DragOutCleanupTargets> {
        let rec = self.records.get_mut(&blob_id)?;
        rec.cancel_token.store(true, Ordering::Release);
        let placeholder = rec.placeholder_path.take();
        let bookmark = rec.placeholder_bookmark.take();
        let inbox = rec.inbox_completed_path.take();
        if let Some(p) = &placeholder {
            let _ = std::fs::remove_file(p);
        }
        if let Some(i) = &inbox {
            let _ = std::fs::remove_file(i);
        }
        if rec.phase == DragOutPhase::Cancelled {
            self.remove_record(blob_id);
        } else {
            rec.phase = DragOutPhase::Failed;
        }
        Some((placeholder, bookmark, inbox))
    }

    /// 仅当记录仍处于 [`DragOutPhase::Failed`] 时从 HUD 与记录表中移除（用于失败提示定时消隐）。
    pub fn remove_failed_record(&mut self, blob_id: u64) -> bool {
        let is_failed = self
            .records
            .get(&blob_id)
            .is_some_and(|r| r.phase == DragOutPhase::Failed);
        if is_failed {
            self.remove_record(blob_id);
            true
        } else {
            false
        }
    }

    /// 主动取消传输并置位共享取消令牌、清理临时文件与占位文件，返回 `(placeholder_path, bookmark, inbox_path)`
    /// 供 macOS 运行时通过 `minimalBookmark` 清理已被用户移动的占位文件。
    pub fn cancel_transfer_with_cleanup(&mut self, blob_id: u64) -> Option<DragOutCleanupTargets> {
        let mut rec = self.records.remove(&blob_id)?;
        rec.cancel_token.store(true, Ordering::Release);
        rec.phase = DragOutPhase::Cancelled;
        let placeholder = rec.placeholder_path.take();
        let bookmark = rec.placeholder_bookmark.take();
        let inbox = rec.inbox_completed_path.take();
        if let Some(p) = &placeholder {
            let _ = std::fs::remove_file(p);
        }
        if let Some(i) = &inbox {
            let _ = std::fs::remove_file(i);
        }
        self.ordered_hud_ids.retain(|&id| id != blob_id);
        Some((placeholder, bookmark, inbox))
    }

    /// 主动取消传输并清理临时文件与占位文件。
    pub fn cancel_transfer(&mut self, blob_id: u64) -> bool {
        self.cancel_transfer_with_cleanup(blob_id).is_some()
    }

    /// 在 Finder `600ms` 取消宽限期后评估需要取消清理的传输 ID 列表（仅取消未挂载占位的传输）。
    #[must_use]
    pub fn evaluate_cancel_grace(
        &self,
        blob_ids: &[u64],
        drag_operation_empty: bool,
        ended_at_ms: u64,
        now_ms: u64,
    ) -> Vec<u64> {
        if !drag_operation_empty || now_ms.saturating_sub(ended_at_ms) < FINDER_CANCEL_GRACE_MS {
            return Vec::new();
        }
        blob_ids
            .iter()
            .copied()
            .filter(|id| {
                self.records.get(id).is_some_and(|rec| {
                    rec.placeholder_path.is_none() && rec.placeholder_bookmark.is_none()
                })
            })
            .collect()
    }

    /// 查询单条传输记录快照。
    #[must_use]
    pub fn record(&self, blob_id: u64) -> Option<&TransferRecord> {
        self.records.get(&blob_id)
    }

    /// 返回当前应在非激活 HUD 中展示的记录（最多尾部 3 条）。
    #[must_use]
    pub fn visible_hud_records(&self) -> Vec<TransferRecord> {
        let all: Vec<TransferRecord> = self
            .ordered_hud_ids
            .iter()
            .filter_map(|id| self.records.get(id))
            .filter(|rec| rec.show_in_hud)
            .cloned()
            .collect();
        let start = all.len().saturating_sub(3);
        all[start..].to_vec()
    }

    /// 移除已完结记录。
    pub fn remove_record(&mut self, blob_id: u64) {
        self.records.remove(&blob_id);
        self.ordered_hud_ids.retain(|&id| id != blob_id);
    }

    /// 快路径直传拖放成功结束时，若记录无 `.downloading` 占位且处于已完成态，摘除记录并返回待删临时文件路径。
    pub fn take_fast_path_completed_cleanup(&mut self, blob_id: u64) -> Option<PathBuf> {
        let is_fast_completed = self.records.get(&blob_id).is_some_and(|rec| {
            rec.phase == DragOutPhase::Completed
                && rec.placeholder_path.is_none()
                && rec.placeholder_bookmark.is_none()
        });
        if !is_fast_completed {
            return None;
        }
        let rec = self.records.remove(&blob_id)?;
        self.ordered_hud_ids.retain(|&id| id != blob_id);
        rec.inbox_completed_path
    }

    /// 排空全部未结传输记录并返回其本地占位/临时文件清理目标（供进程退出或会话收尾 `cleanup_all` 使用）。
    pub fn drain_all_cleanup_targets(&mut self) -> Vec<DragOutCleanupTargets> {
        self.ordered_hud_ids.clear();
        self.records
            .drain()
            .map(|(_, mut rec)| {
                rec.cancel_token.store(true, Ordering::Release);
                let placeholder = rec.placeholder_path.take();
                let bookmark = rec.placeholder_bookmark.take();
                let inbox = rec.inbox_completed_path.take();
                (placeholder, bookmark, inbox)
            })
            .collect()
    }
}

/// 格式化传输字节数为人类可读字符串（供非激活 HUD 展示）。
#[must_use]
pub fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 格式化传输速率为人类可读字符串（如 `"12.4 MB/s"`）。
#[must_use]
pub fn format_speed_human(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", format_bytes_human(bytes_per_sec as u64))
}

/// 格式化非激活 HUD 的单条字节与速率明细文案（供 AppKit HUD 与离线单元测试共用）。
#[must_use]
pub fn format_hud_detail_line(rec: &TransferRecord) -> String {
    match rec.phase {
        DragOutPhase::Transferring => {
            let pct = if rec.total_bytes > 0 {
                ((rec.received_bytes as f64 / rec.total_bytes as f64) * 100.0).min(100.0)
            } else {
                0.0
            };
            if rec.speed_bytes_per_sec > 1.0 {
                format!(
                    "{:.0}% · {} / {} · {}",
                    pct,
                    format_bytes_human(rec.received_bytes),
                    format_bytes_human(rec.total_bytes),
                    format_speed_human(rec.speed_bytes_per_sec)
                )
            } else {
                format!(
                    "{:.0}% · {} / {}",
                    pct,
                    format_bytes_human(rec.received_bytes),
                    format_bytes_human(rec.total_bytes)
                )
            }
        }
        DragOutPhase::Completed => format!("已完成 · {}", format_bytes_human(rec.total_bytes)),
        DragOutPhase::Failed => "传输失败".to_string(),
        DragOutPhase::Cancelled => "已取消".to_string(),
    }
}
