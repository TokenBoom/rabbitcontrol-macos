//! macOS AppKit `NSFilePromiseProviderDelegate`（0ms 流式拖出 + `minimalBookmark`）与
//! 非激活悬浮进度 HUD（`NSPanel(.nonactivatingPanel)`）。
//!
//! 全部 ObjC / AppKit `unsafe` 调用均集中于本私有子模块，并严格附带 `// SAFETY:` 注释。

#![cfg(target_os = "macos")]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{
    define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::{
    NSBackingStoreType, NSButton, NSColor, NSDraggingItem, NSFilePromiseProvider,
    NSFilePromiseProviderDelegate, NSFont, NSPanel, NSScreen, NSTextField, NSView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSData, NSError, NSOperationQueue, NSString, NSURLBookmarkCreationOptions,
    NSURLBookmarkResolutionOptions, NSURL,
};
use objc2_uniform_type_identifiers::UTType;

use crate::drag_drop::{
    atomic_swap_placeholder, create_placeholder_file_safely, deliver_promise_file_safely,
    execute_cancellable_placeholder_swap, format_hud_detail_line, sanitize_drop_filename,
    DragOutCoordinatorState, DragOutItemDescriptor, DragOutPhase, PendingPlaceholderSwap,
    TransferRecord, FAILED_HUD_DISMISS_MS, FINDER_CANCEL_GRACE_MS,
};
use crate::ipc_security::remove_regular_file_only;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

type CancelBlobCallback = Arc<dyn Fn(u64) + Send + Sync>;

/// 进程级全局拖出协调器状态（仅在 `--dock-proxy` 子进程中使用）。
pub(crate) struct DragOutRuntime {
    state: Mutex<DragOutCoordinatorState>,
    cancel_callback: Mutex<Option<CancelBlobCallback>>,
    promises: Mutex<std::collections::HashMap<u64, Arc<PromiseSharedState>>>,
}

static DRAG_OUT_RUNTIME: OnceLock<Arc<DragOutRuntime>> = OnceLock::new();

pub(crate) fn drag_out_runtime() -> &'static Arc<DragOutRuntime> {
    DRAG_OUT_RUNTIME.get_or_init(|| {
        Arc::new(DragOutRuntime {
            state: Mutex::new(DragOutCoordinatorState::new()),
            cancel_callback: Mutex::new(None),
            promises: Mutex::new(std::collections::HashMap::new()),
        })
    })
}

struct PromiseSharedState {
    blob_id: u64,
    original_filename: String,
    inbox_path: Mutex<Option<PathBuf>>,
    failed_or_cancelled: std::sync::atomic::AtomicBool,
}

impl DragOutRuntime {
    pub(crate) fn set_cancel_callback(&self, cb: Arc<dyn Fn(u64) + Send + Sync>) {
        *self
            .cancel_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    pub(crate) fn register_started(
        &self,
        blob_id: u64,
        filename: &str,
        total_bytes: u64,
    ) -> DragOutItemDescriptor {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.register_started(blob_id, filename, total_bytes, now_epoch_ms())
    }

    pub(crate) fn update_progress(&self, blob_id: u64, received_bytes: u64, total_bytes: u64) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.update_progress(blob_id, received_bytes, total_bytes, now_epoch_ms());
        }
        refresh_hud_on_main();
    }

    pub(crate) fn mark_completed(&self, blob_id: u64, inbox_path: PathBuf, total_bytes: u64) {
        let swap_task = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.mark_completed(blob_id, inbox_path.clone(), total_bytes, now_epoch_ms())
        };
        if let Some(PendingPlaceholderSwap {
            placeholder_path,
            placeholder_bookmark,
            inbox_path: taken_inbox,
            filename,
            cancel_token,
        }) = swap_task
        {
            // Proxy P1-7 / P1-2：将可能触发跨卷 512 MiB 拷贝的 `atomic_swap_placeholder` 彻底卸载到后台线程，
            // 移交 `inbox_completed_path` 所有权并携带共享 `cancel_token` 在替换前后二次校验取消态，
            // 线程创建失败时同步清理占位与临时文件，绝不阻塞 AppKit 主线程或泄漏文件。
            let fallback_placeholder = placeholder_path.clone();
            let fallback_bookmark = placeholder_bookmark.clone();
            let fallback_inbox = taken_inbox.clone();
            if let Err(err) = std::thread::Builder::new()
                .name("rc-drag-swap".to_string())
                .spawn(move || {
                    let swap_res = autoreleasepool(|_| {
                        if cancel_token.load(std::sync::atomic::Ordering::Acquire) {
                            cleanup_moved_placeholder_and_inbox(
                                placeholder_path.as_deref(),
                                placeholder_bookmark.as_deref(),
                                Some(&taken_inbox),
                            );
                            return Ok(None);
                        }
                        let resolved = resolve_placeholder_via_bookmark(
                            placeholder_path.as_deref(),
                            placeholder_bookmark.as_deref(),
                        );
                        let fallback = default_downloads_dir();
                        let res = execute_cancellable_placeholder_swap(
                            resolved.as_deref(),
                            &taken_inbox,
                            &filename,
                            &fallback,
                            &cancel_token,
                        );
                        if cancel_token.load(std::sync::atomic::Ordering::Acquire) {
                            cleanup_moved_placeholder_and_inbox(
                                placeholder_path.as_deref(),
                                placeholder_bookmark.as_deref(),
                                Some(&taken_inbox),
                            );
                        }
                        res
                    });
                    if let Err(swap_err) = swap_res {
                        eprintln!(
                            "[rc-dock-proxy] background drag placeholder swap failed: {swap_err}"
                        );
                    }
                    let rt = drag_out_runtime();
                    {
                        let mut st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.remove_record(blob_id);
                    }
                    rt.promises
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&blob_id);
                    refresh_hud_on_main();
                })
            {
                eprintln!("[rc-dock-proxy] spawn rc-drag-swap failed: {err}");
                autoreleasepool(|_| {
                    cleanup_moved_placeholder_and_inbox(
                        fallback_placeholder.as_deref(),
                        fallback_bookmark.as_deref(),
                        Some(&fallback_inbox),
                    );
                });
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.remove_record(blob_id);
                }
                self.promises
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&blob_id);
                refresh_hud_on_main();
            }
            return;
        }
        if let Some(p) = self
            .promises
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&blob_id)
            .cloned()
        {
            *p.inbox_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(inbox_path);
        }
        refresh_hud_on_main();
    }

    pub(crate) fn mark_failed(&self, blob_id: u64) {
        if let Some(p) = self
            .promises
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&blob_id)
        {
            p.failed_or_cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let cleanup = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.mark_failed(blob_id)
        };
        if let Some((placeholder, bookmark, inbox)) = cleanup {
            autoreleasepool(|_| {
                cleanup_moved_placeholder_and_inbox(
                    placeholder.as_deref(),
                    bookmark.as_deref(),
                    inbox.as_deref(),
                );
            });
        }
        refresh_hud_on_main();
        // 失败提示短暂停留后自动从 HUD 与记录表中移除，杜绝失败条目永驻。
        let _ = std::thread::Builder::new()
            .name("rc-drag-fail-hud".to_string())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(FAILED_HUD_DISMISS_MS));
                let rt = drag_out_runtime();
                let removed = {
                    let mut st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.remove_failed_record(blob_id)
                };
                if removed {
                    refresh_hud_on_main();
                }
            });
    }

    pub(crate) fn cancel_transfer(&self, blob_id: u64) {
        if let Some(cb) = self
            .cancel_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            cb(blob_id);
        }
        if let Some(p) = self
            .promises
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&blob_id)
        {
            p.failed_or_cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let cleanup = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cancel_transfer_with_cleanup(blob_id)
        };
        if let Some((placeholder, bookmark, inbox)) = cleanup {
            autoreleasepool(|_| {
                cleanup_moved_placeholder_and_inbox(
                    placeholder.as_deref(),
                    bookmark.as_deref(),
                    inbox.as_deref(),
                );
            });
        }
        refresh_hud_on_main();
    }

    pub(crate) fn abandon_unclaimed(&self, blob_id: u64) {
        let should_cancel = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.record(blob_id)
                .is_some_and(|r| !r.is_claimed_by_drag_out)
        };
        if should_cancel {
            self.cancel_transfer(blob_id);
        }
    }

    /// 清理全部未认领或残留的拖出临时 `.part` 与 `.downloading` 占位文件并关闭 HUD。
    pub fn cleanup_all(&self) {
        let promises: Vec<Arc<PromiseSharedState>> = self
            .promises
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, p)| p)
            .collect();
        for p in promises {
            p.failed_or_cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let targets = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.drain_all_cleanup_targets()
        };
        autoreleasepool(|_| {
            for (placeholder, bookmark, inbox) in targets {
                cleanup_moved_placeholder_and_inbox(
                    placeholder.as_deref(),
                    bookmark.as_deref(),
                    inbox.as_deref(),
                );
            }
        });
        refresh_hud_on_main();
    }

    pub(crate) fn note_dragging_session_ended(&self, blob_ids: Vec<u64>, operation_empty: bool) {
        if blob_ids.is_empty() || !operation_empty {
            return;
        }
        let ended_at = now_epoch_ms();
        let _ = std::thread::Builder::new()
            .name("rc-drag-grace".to_string())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(FINDER_CANCEL_GRACE_MS));
                let rt = drag_out_runtime();
                let to_cancel = {
                    let st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.evaluate_cancel_grace(&blob_ids, true, ended_at, now_epoch_ms())
                };
                for bid in to_cancel {
                    rt.cancel_transfer(bid);
                }
            });
    }

    /// 构造 `NSDraggingItem`（统一走 `NSFilePromiseProvider`，消除裸 `NSURL` 1.5s 提前删盘截断风险）。
    pub(crate) fn make_dragging_item(
        &self,
        _mtm: MainThreadMarker,
        desc: &DragOutItemDescriptor,
        local_pt: CGPoint,
        offset_idx: usize,
    ) -> Option<Retained<NSDraggingItem>> {
        let rec_snapshot = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.register_started(
                desc.blob_id,
                &desc.filename,
                desc.total_bytes,
                now_epoch_ms(),
            );
            st.claim_for_drag_out(desc.blob_id).cloned()?
        };

        let offset = (offset_idx as f64) * 6.0;
        let drag_frame = CGRect::new(
            CGPoint::new(local_pt.x - 24.0 + offset, local_pt.y - 24.0 - offset),
            CGSize::new(48.0, 48.0),
        );

        let workspace = NSWorkspace::sharedWorkspace();
        let icon = icon_for_filename(&workspace, &rec_snapshot.filename);
        icon.setSize(CGSize::new(48.0, 48.0));

        let shared = Arc::new(PromiseSharedState {
            blob_id: desc.blob_id,
            original_filename: rec_snapshot.filename.clone(),
            inbox_path: Mutex::new(rec_snapshot.inbox_completed_path.clone()),
            failed_or_cancelled: std::sync::atomic::AtomicBool::new(false),
        });
        self.promises
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(desc.blob_id, Arc::clone(&shared));

        let delegate = RcFilePromiseDelegate::new(shared);
        let file_type = uti_for_filename(&rec_snapshot.filename);
        let provider = NSFilePromiseProvider::initWithFileType_delegate(
            NSFilePromiseProvider::alloc(),
            &file_type,
            ProtocolObject::from_ref(&*delegate),
        );
        // 保持 delegate 存活（NSFilePromiseProvider.delegate 为 weak 引用）。
        // 由 `userInfo` 强持有 delegate，直到 Finder 释放 provider 为止。
        // SAFETY: `delegate` 继承自 `NSObject`，作为 `userInfo` 持有以维持强引用生命周期。
        unsafe {
            provider.setUserInfo(Some(delegate.as_ref()));
        }

        let writer = ProtocolObject::from_ref(&*provider);
        let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);
        // SAFETY: `icon` 为合法 `NSImage`。
        unsafe {
            item.setDraggingFrame_contents(drag_frame, Some(icon.as_ref()));
        }
        Some(item)
    }
}

fn uti_for_filename(filename: &str) -> Retained<NSString> {
    if let Some(ext) = Path::new(filename).extension().and_then(|e| e.to_str()) {
        if !ext.is_empty() {
            let ext_ns = NSString::from_str(ext);
            if let Some(ut) = UTType::typeWithFilenameExtension(&ext_ns) {
                return ut.identifier();
            }
        }
    }
    NSString::from_str("public.data")
}

fn icon_for_filename(workspace: &NSWorkspace, filename: &str) -> Retained<objc2_app_kit::NSImage> {
    if let Some(ext) = Path::new(filename).extension().and_then(|e| e.to_str()) {
        if !ext.is_empty() {
            let ext_ns = NSString::from_str(ext);
            if let Some(ut) = UTType::typeWithFilenameExtension(&ext_ns) {
                return workspace.iconForContentType(&ut);
            }
        }
    }
    // SAFETY: `UTType::typeWithIdentifier` 传入系统标准常量 `"public.data"`。
    let fallback_ut = UTType::typeWithIdentifier(&NSString::from_str("public.data"));
    if let Some(ut) = fallback_ut {
        workspace.iconForContentType(&ut)
    } else {
        workspace.iconForFile(&NSString::from_str("/"))
    }
}

fn default_downloads_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join("Downloads")
}

fn resolve_placeholder_via_bookmark(
    placeholder: Option<&Path>,
    bookmark: Option<&[u8]>,
) -> Option<PathBuf> {
    if let Some(bmk_bytes) = bookmark {
        let data = NSData::with_bytes(bmk_bytes);
        let mut stale = objc2::runtime::Bool::NO;
        let opts = NSURLBookmarkResolutionOptions::WithoutUI
            | NSURLBookmarkResolutionOptions::WithoutMounting;
        // SAFETY: `data` 为有效 `NSData`，`&mut stale` 为有效可变指针，调用系统只读解析 API。
        if let Ok(url) = unsafe {
            NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
                &data,
                opts,
                None,
                &raw mut stale,
            )
        } {
            if let Some(p) = url.path() {
                return Some(PathBuf::from(p.to_string()));
            }
        }
    }
    placeholder.map(Path::to_path_buf)
}

fn cleanup_moved_placeholder_and_inbox(
    placeholder: Option<&Path>,
    bookmark: Option<&[u8]>,
    inbox: Option<&Path>,
) {
    if let Some(resolved) = resolve_placeholder_via_bookmark(placeholder, bookmark) {
        remove_regular_file_only(&resolved);
    }
    if let Some(orig) = placeholder {
        remove_regular_file_only(orig);
    }
    if let Some(inbox_path) = inbox {
        remove_regular_file_only(inbox_path);
    }
}

struct PromiseIvars {
    shared: Arc<PromiseSharedState>,
    queue: Retained<NSOperationQueue>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "RcDockProxyFilePromiseDelegate"]
    #[ivars = PromiseIvars]
    struct RcFilePromiseDelegate;

    unsafe impl NSObjectProtocol for RcFilePromiseDelegate {}

    unsafe impl NSFilePromiseProviderDelegate for RcFilePromiseDelegate {
        #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
        fn file_name_for_type(
            &self,
            _provider: &NSFilePromiseProvider,
            _file_type: &NSString,
        ) -> Retained<NSString> {
            let shared = &self.ivars().shared;
            let safe_name = sanitize_drop_filename(&shared.original_filename);
            let completed = shared
                .inbox_path
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
            if completed {
                NSString::from_str(&safe_name)
            } else {
                NSString::from_str(&format!("{safe_name}.downloading"))
            }
        }

        #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
        fn write_promise_to_url(
            &self,
            _provider: &NSFilePromiseProvider,
            url: &NSURL,
            completion_handler: &block2::DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let shared = &self.ivars().shared;
            if shared
                .failed_or_cancelled
                .load(std::sync::atomic::Ordering::Acquire)
            {
                drag_out_runtime()
                    .promises
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&shared.blob_id);
                completion_handler.call((std::ptr::null_mut(),));
                return;
            }
            let Some(dest_str) = url.path() else {
                completion_handler.call((std::ptr::null_mut(),));
                return;
            };
            let dest_path = PathBuf::from(dest_str.to_string());
            let is_placeholder = dest_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".downloading"));

            let inbox_opt = shared
                .inbox_path
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();

            // 快路径 1：在查询文件名之前文件已全部到达（全程 symlink_metadata / O_NOFOLLOW / atomic_swap_placeholder，
            // 仅在链接或完整拷贝成功后删除 `&inbox`，绝不静默丢弃用户文件）。
            if let Some(inbox) = inbox_opt {
                let fallback = default_downloads_dir();
                let safe_name = sanitize_drop_filename(&shared.original_filename);
                if !is_placeholder {
                    if let Err(err) =
                        deliver_promise_file_safely(&inbox, &dest_path, &safe_name, &fallback)
                    {
                        eprintln!(
                            "[rc-dock-proxy] safe promise delivery failed (preserving inbox {}): {err}",
                            inbox.display()
                        );
                    }
                    completion_handler.call((std::ptr::null_mut(),));
                    let rt = drag_out_runtime();
                    rt.promises
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&shared.blob_id);
                    {
                        let mut st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.remove_record(shared.blob_id);
                    }
                    refresh_hud_on_main();
                    return;
                }
                // 快路径 2：在 fileNameForType 与 writePromiseToURL 之间刚完成。
                let _ = create_placeholder_file_safely(&dest_path);
                completion_handler.call((std::ptr::null_mut(),));
                let _ = atomic_swap_placeholder(Some(&dest_path), &inbox, &safe_name, &fallback);
                let rt = drag_out_runtime();
                rt.promises
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&shared.blob_id);
                {
                    let mut st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.remove_record(shared.blob_id);
                }
                refresh_hud_on_main();
                return;
            }

            // 流式大文件路径：<1ms 写 0 字节 `.downloading` 占位 + 采集 `minimalBookmark` 防用户移动。
            let _ = create_placeholder_file_safely(&dest_path);
            let bookmark = url
                .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                    NSURLBookmarkCreationOptions::MinimalBookmark,
                    None,
                    None,
                )
                .ok()
                .map(|d| d.to_vec());
            completion_handler.call((std::ptr::null_mut(),));

            let rt = drag_out_runtime();
            let swap_now = {
                let mut st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                st.attach_placeholder(shared.blob_id, dest_path.clone(), bookmark.clone())
            };
            if let Some((inbox, filename)) = swap_now {
                let resolved =
                    resolve_placeholder_via_bookmark(Some(&dest_path), bookmark.as_deref());
                let fallback = default_downloads_dir();
                let _ = atomic_swap_placeholder(resolved.as_deref(), &inbox, &filename, &fallback);
                rt.promises
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&shared.blob_id);
                let mut st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                st.remove_record(shared.blob_id);
            }
            refresh_hud_on_main();
        }

        #[unsafe(method_id(operationQueueForFilePromiseProvider:))]
        fn operation_queue(&self, _provider: &NSFilePromiseProvider) -> Retained<NSOperationQueue> {
            self.ivars().queue.clone()
        }
    }
);

impl RcFilePromiseDelegate {
    fn new(shared: Arc<PromiseSharedState>) -> Retained<Self> {
        let queue = NSOperationQueue::new();
        queue.setMaxConcurrentOperationCount(2);
        let this = Self::alloc().set_ivars(PromiseIvars { shared, queue });
        // SAFETY: 继承自 `NSObject`，调用标准 `init` 构造实例。
        unsafe { msg_send![super(this), init] }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 非激活悬浮进度 HUD (`NSPanel(.nonactivatingPanel)`) — UX-P2-3
// ─────────────────────────────────────────────────────────────────────────────

const HUD_MAX_ROWS: usize = 3;
const HUD_WIDTH_PT: f64 = 340.0;
const HUD_ROW_HEIGHT_PT: f64 = 52.0;
const HUD_VERT_PAD_PT: f64 = 10.0;
const HUD_HORIZ_PAD_PT: f64 = 14.0;
const HUD_PROGRESS_HEIGHT_PT: f64 = 3.0;
const HUD_CANCEL_BTN_SIZE_PT: f64 = 20.0;

struct HudCancelTargetIvars {
    blob_id: Cell<u64>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "RcDockProxyHudCancelTarget"]
    #[ivars = HudCancelTargetIvars]
    struct RcHudCancelTarget;

    unsafe impl NSObjectProtocol for RcHudCancelTarget {}

    impl RcHudCancelTarget {
        #[unsafe(method(onCancelClicked:))]
        fn on_cancel_clicked(&self, _sender: Option<&AnyObject>) {
            let bid = self.ivars().blob_id.get();
            if bid != 0 {
                drag_out_runtime().cancel_transfer(bid);
            }
        }
    }
);

impl RcHudCancelTarget {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(HudCancelTargetIvars {
            blob_id: Cell::new(0),
        });
        // SAFETY: 继承自 `NSObject`，调用标准 `init` 构造按钮 action 目标对象。
        unsafe { msg_send![super(this), init] }
    }
}

struct HudRow {
    container: Retained<NSView>,
    title_label: Retained<NSTextField>,
    detail_label: Retained<NSTextField>,
    progress_track: Retained<NSView>,
    progress_fill: Retained<NSView>,
    cancel_btn: Retained<NSButton>,
    cancel_target: Retained<RcHudCancelTarget>,
}

impl HudRow {
    fn new(mtm: MainThreadMarker) -> Self {
        let row_w = HUD_WIDTH_PT - HUD_HORIZ_PAD_PT * 2.0;
        let container = NSView::initWithFrame(
            NSView::alloc(mtm),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(row_w, HUD_ROW_HEIGHT_PT),
            ),
        );

        let text_w = row_w - HUD_CANCEL_BTN_SIZE_PT - 8.0;
        let title_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        title_label.setFrame(CGRect::new(
            CGPoint::new(0.0, 30.0),
            CGSize::new(text_w, 16.0),
        ));
        title_label.setFont(Some(&NSFont::systemFontOfSize(11.5)));
        title_label.setTextColor(Some(&NSColor::whiteColor()));
        title_label.setMaximumNumberOfLines(1);

        let detail_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        detail_label.setFrame(CGRect::new(
            CGPoint::new(0.0, 14.0),
            CGSize::new(text_w, 14.0),
        ));
        detail_label.setFont(Some(&NSFont::systemFontOfSize(10.0)));
        detail_label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.72,
        )));
        detail_label.setMaximumNumberOfLines(1);

        let progress_track = NSView::initWithFrame(
            NSView::alloc(mtm),
            CGRect::new(
                CGPoint::new(0.0, 5.0),
                CGSize::new(row_w, HUD_PROGRESS_HEIGHT_PT),
            ),
        );
        progress_track.setWantsLayer(true);
        if let Some(layer) = progress_track.layer() {
            layer.setCornerRadius(HUD_PROGRESS_HEIGHT_PT * 0.5);
            layer.setMasksToBounds(true);
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.18).CGColor();
            layer.setBackgroundColor(Some(&bg));
        }

        let progress_fill = NSView::initWithFrame(
            NSView::alloc(mtm),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(0.0, HUD_PROGRESS_HEIGHT_PT),
            ),
        );
        progress_fill.setWantsLayer(true);
        if let Some(layer) = progress_fill.layer() {
            layer.setCornerRadius(HUD_PROGRESS_HEIGHT_PT * 0.5);
            let accent =
                NSColor::colorWithSRGBRed_green_blue_alpha(0.36, 0.67, 1.0, 0.96).CGColor();
            layer.setBackgroundColor(Some(&accent));
        }
        progress_track.addSubview(&progress_fill);

        let cancel_target = RcHudCancelTarget::new();
        let cancel_btn = NSButton::initWithFrame(
            NSButton::alloc(mtm),
            CGRect::new(
                CGPoint::new(row_w - HUD_CANCEL_BTN_SIZE_PT, 24.0),
                CGSize::new(HUD_CANCEL_BTN_SIZE_PT, HUD_CANCEL_BTN_SIZE_PT),
            ),
        );
        cancel_btn.setBordered(false);
        cancel_btn.setTitle(&NSString::from_str("×"));
        cancel_btn.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        cancel_btn.setContentTintColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.78,
        )));
        cancel_btn.setToolTip(Some(&NSString::from_str("取消传输")));
        // SAFETY: `cancel_target` 强持有于 `HudRow`，且实现了 `onCancelClicked:` 选择子。
        unsafe {
            cancel_btn.setTarget(Some(&cancel_target));
            cancel_btn.setAction(Some(sel!(onCancelClicked:)));
        }

        container.addSubview(&title_label);
        container.addSubview(&detail_label);
        container.addSubview(&progress_track);
        container.addSubview(&cancel_btn);
        container.setHidden(true);

        Self {
            container,
            title_label,
            detail_label,
            progress_track,
            progress_fill,
            cancel_btn,
            cancel_target,
        }
    }

    fn apply_record(&self, rec: &TransferRecord, y_origin: f64) {
        let row_w = HUD_WIDTH_PT - HUD_HORIZ_PAD_PT * 2.0;
        self.container.setHidden(false);
        self.container.setFrame(CGRect::new(
            CGPoint::new(HUD_HORIZ_PAD_PT, y_origin),
            CGSize::new(row_w, HUD_ROW_HEIGHT_PT),
        ));
        self.title_label
            .setStringValue(&NSString::from_str(&rec.filename));
        self.detail_label
            .setStringValue(&NSString::from_str(&format_hud_detail_line(rec)));
        self.cancel_target.ivars().blob_id.set(rec.blob_id);
        self.cancel_btn
            .setHidden(rec.phase != DragOutPhase::Transferring);

        let ratio = match rec.phase {
            DragOutPhase::Completed => 1.0,
            DragOutPhase::Transferring if rec.total_bytes > 0 => {
                (rec.received_bytes as f64 / rec.total_bytes as f64).clamp(0.0, 1.0)
            }
            _ => 0.0,
        };
        self.progress_track.setFrame(CGRect::new(
            CGPoint::new(0.0, 5.0),
            CGSize::new(row_w, HUD_PROGRESS_HEIGHT_PT),
        ));
        self.progress_fill.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new((row_w * ratio).round(), HUD_PROGRESS_HEIGHT_PT),
        ));
    }

    fn hide(&self) {
        self.cancel_target.ivars().blob_id.set(0);
        self.container.setHidden(true);
    }
}

thread_local! {
    static TRANSFER_HUD: RefCell<Option<Rc<NonActivatingTransferHud>>> = const { RefCell::new(None) };
}

struct NonActivatingTransferHud {
    panel: Retained<NSPanel>,
    bg_view: Retained<NSVisualEffectView>,
    rows: [HudRow; HUD_MAX_ROWS],
}

impl NonActivatingTransferHud {
    fn new(mtm: MainThreadMarker) -> Self {
        let init_h = HUD_ROW_HEIGHT_PT + HUD_VERT_PAD_PT * 2.0;
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(HUD_WIDTH_PT, init_h));
        let mask = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect,
            mask,
            NSBackingStoreType::Buffered,
            false,
        );
        // `NSStatusWindowLevel` = 25，浮于普通窗上方且绝不抢焦。
        panel.setLevel(25);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setHidesOnDeactivate(false);
        panel.setBecomesKeyOnlyIfNeeded(true);

        let bg_view = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), rect);
        bg_view.setMaterial(NSVisualEffectMaterial::HUDWindow);
        bg_view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        bg_view.setState(NSVisualEffectState::Active);
        bg_view.setWantsLayer(true);
        if let Some(layer) = bg_view.layer() {
            layer.setCornerRadius(10.0);
            layer.setMasksToBounds(true);
        }

        let rows = [HudRow::new(mtm), HudRow::new(mtm), HudRow::new(mtm)];
        for row in &rows {
            bg_view.addSubview(&row.container);
        }
        panel.setContentView(Some(&bg_view));

        Self {
            panel,
            bg_view,
            rows,
        }
    }

    fn update(&self, mtm: MainThreadMarker, records: &[TransferRecord]) {
        if records.is_empty() {
            for row in &self.rows {
                row.hide();
            }
            self.panel.orderOut(None);
            return;
        }
        let count = records.len().min(HUD_MAX_ROWS);
        let height = (count as f64) * HUD_ROW_HEIGHT_PT + HUD_VERT_PAD_PT * 2.0;
        self.bg_view.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(HUD_WIDTH_PT, height),
        ));
        for (idx, row) in self.rows.iter().enumerate() {
            if let Some(rec) = records.get(idx) {
                let y = height - HUD_VERT_PAD_PT - ((idx + 1) as f64) * HUD_ROW_HEIGHT_PT;
                row.apply_record(rec, y);
            } else {
                row.hide();
            }
        }
        if let Some(screen) = NSScreen::mainScreen(mtm) {
            let vf = screen.visibleFrame();
            let frame = CGRect::new(
                CGPoint::new(
                    vf.origin.x + vf.size.width - HUD_WIDTH_PT - 18.0,
                    vf.origin.y + vf.size.height - height - 14.0,
                ),
                CGSize::new(HUD_WIDTH_PT, height),
            );
            self.panel.setFrame_display(frame, true);
        }
        if !self.panel.isVisible() {
            self.panel.orderFrontRegardless();
        }
    }
}

fn refresh_hud_on_main() {
    let block = RcBlock::new(|| {
        if let Some(mtm) = MainThreadMarker::new() {
            let records = {
                let st = drag_out_runtime()
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.visible_hud_records()
            };
            // 先释放 `TRANSFER_HUD` 的 `RefCell` 可变借用，再调用 `setFrame_display` / `orderFrontRegardless`，
            // 彻底杜绝 AppKit 同步回调重入导致 `RefCell` BorrowMutError Panic。
            let hud = TRANSFER_HUD.with(|cell| {
                let mut borrow = cell.borrow_mut();
                Rc::clone(borrow.get_or_insert_with(|| Rc::new(NonActivatingTransferHud::new(mtm))))
            });
            hud.update(mtm, &records);
        }
    });
    let main_q = NSOperationQueue::mainQueue();
    // SAFETY: `block` 在主线程读取最新 `visible_hud_records()` 快照并执行 AppKit HUD 更新。
    unsafe {
        main_q.addOperationWithBlock(&block);
    }
}
