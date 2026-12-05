//! 窗口双向文件拖放状态机与路径工具（拖入过滤 + 0ms `NSFilePromiseProvider` 流式拖出 + 非激活 HUD）。
//!
//! 设计参考自 MIT 协议项目 OpenUU (`DragOutTransferCoordinator.swift`, `Copyright (c) 2026 onekb`)：
//! - 拖入校验：排除目录、弹窗、自拖自放与超过 `512 MiB` 的超大文件；
//! - 拖出判定：左键按住拖拽期间移出 `bounds.inset(2, 2)` 触发本地 `NSDraggingSession`；
//! - 流式拖出：小文件快路径直接交付，大文件 `< 1ms` 写 0 字节 `.downloading` 占位 + `minimalBookmark` 防移动 +
//!   完成原子替换与重名消歧 `name (2).ext` + `600ms` Finder 取消宽限期 + `180ms` 去抖非激活 HUD。

#![deny(unsafe_code)]

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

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

/// 在目标目录下生成不重名的最终文件路径（冲突时按 `name (2).ext`、`name (3).ext` 递增消歧）。
#[must_use]
pub fn resolve_unique_destination(dir: &Path, preferred_name: &str) -> PathBuf {
    let clean = sanitize_drop_filename(preferred_name);
    let candidate = dir.join(&clean);
    if !candidate.exists() {
        return candidate;
    }
    let path_obj = Path::new(&clean);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&clean);
    let ext = path_obj.extension().and_then(|e| e.to_str());
    for idx in 2..=999 {
        let next = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({idx}).{e}"),
            _ => format!("{stem} ({idx})"),
        };
        let next_path = dir.join(&next);
        if !next_path.exists() {
            return next_path;
        }
    }
    dir.join(format!("{}-{clean}", uuid::Uuid::new_v4()))
}

/// 将已完成的临时文件原子替换到占位文件所在目录（自动删除 `.downloading` 占位与防重名）。
pub fn atomic_swap_placeholder(
    placeholder_path: Option<&Path>,
    inbox_file: &Path,
    preferred_name: &str,
    fallback_dir: &Path,
) -> io::Result<PathBuf> {
    let target_dir = placeholder_path
        .and_then(Path::parent)
        .filter(|dir| dir.exists())
        .unwrap_or(fallback_dir);

    if let Some(p) = placeholder_path {
        let _ = std::fs::remove_file(p);
    }

    let final_path = resolve_unique_destination(target_dir, preferred_name);
    if std::fs::rename(inbox_file, &final_path).is_err() {
        std::fs::copy(inbox_file, &final_path)?;
        let _ = std::fs::remove_file(inbox_file);
    }
    Ok(final_path)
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

    /// 标记传输接收完成；若已挂有 `.downloading` 占位文件则返回 `(placeholder, bookmark, filename)` 供调用方立即原子替换。
    pub fn mark_completed(
        &mut self,
        blob_id: u64,
        inbox_path: PathBuf,
        total_bytes: u64,
        now_ms: u64,
    ) -> Option<(Option<PathBuf>, Option<Vec<u8>>, String)> {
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
            });
        if rec.phase == DragOutPhase::Cancelled {
            let _ = std::fs::remove_file(&inbox_path);
            self.remove_record(blob_id);
            return None;
        }
        rec.phase = DragOutPhase::Completed;
        rec.total_bytes = rec.total_bytes.max(total_bytes);
        rec.received_bytes = rec.total_bytes;
        rec.inbox_completed_path = Some(inbox_path);

        if rec.placeholder_path.is_some() || rec.placeholder_bookmark.is_some() {
            let placeholder = rec.placeholder_path.take();
            let bookmark = rec.placeholder_bookmark.take();
            let filename = rec.filename.clone();
            return Some((placeholder, bookmark, filename));
        }
        None
    }

    /// 标记传输失败，清理原始占位与 `inbox_completed_path`，并返回 `(placeholder_path, bookmark, inbox_path)`
    /// 供 macOS 运行时额外通过 `minimalBookmark` 清理用户移动后的占位文件。
    pub fn mark_failed(&mut self, blob_id: u64) -> Option<DragOutCleanupTargets> {
        let rec = self.records.get_mut(&blob_id)?;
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

    /// 主动取消传输并清理临时文件与占位文件，返回 `(placeholder_path, bookmark, inbox_path)`
    /// 供 macOS 运行时通过 `minimalBookmark` 清理已被用户移动的占位文件。
    pub fn cancel_transfer_with_cleanup(&mut self, blob_id: u64) -> Option<DragOutCleanupTargets> {
        let mut rec = self.records.remove(&blob_id)?;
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
