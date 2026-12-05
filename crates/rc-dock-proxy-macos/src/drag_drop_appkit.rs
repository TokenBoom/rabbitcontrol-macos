//! macOS AppKit `NSFilePromiseProviderDelegate`（0ms 流式拖出 + `minimalBookmark`）与
//! 非激活悬浮进度 HUD（`NSPanel(.nonactivatingPanel)`）。
//!
//! 全部 ObjC / AppKit `unsafe` 调用均集中于本私有子模块，并严格附带 `// SAFETY:` 注释。

#![cfg(target_os = "macos")]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSDraggingItem, NSFilePromiseProvider,
    NSFilePromiseProviderDelegate, NSFont, NSPanel, NSScreen, NSTextField,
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
    atomic_swap_placeholder, format_bytes_human, sanitize_drop_filename, DragOutCoordinatorState,
    DragOutItemDescriptor, DragOutPhase, TransferRecord, FAILED_HUD_DISMISS_MS,
    FINDER_CANCEL_GRACE_MS,
};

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
        let visible = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.update_progress(blob_id, received_bytes, total_bytes, now_epoch_ms());
            st.visible_hud_records()
        };
        refresh_hud_on_main(visible);
    }

    pub(crate) fn mark_completed(&self, blob_id: u64, inbox_path: PathBuf, total_bytes: u64) {
        if let Some(p) = self
            .promises
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&blob_id)
            .cloned()
        {
            *p.inbox_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(inbox_path.clone());
        }
        let swap_task = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.mark_completed(blob_id, inbox_path.clone(), total_bytes, now_epoch_ms())
        };
        if let Some((placeholder, bookmark, filename)) = swap_task {
            let resolved =
                resolve_placeholder_via_bookmark(placeholder.as_deref(), bookmark.as_deref());
            let fallback = default_downloads_dir();
            let _ = atomic_swap_placeholder(resolved.as_deref(), &inbox_path, &filename, &fallback);
            let visible = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.remove_record(blob_id);
                st.visible_hud_records()
            };
            self.promises
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&blob_id);
            refresh_hud_on_main(visible);
        }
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
        let (cleanup, visible) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let info = st.mark_failed(blob_id);
            (info, st.visible_hud_records())
        };
        if let Some((placeholder, bookmark, inbox)) = cleanup {
            cleanup_moved_placeholder_and_inbox(
                placeholder.as_deref(),
                bookmark.as_deref(),
                inbox.as_deref(),
            );
        }
        refresh_hud_on_main(visible);
        // 失败提示短暂停留后自动从 HUD 与记录表中移除，杜绝失败条目永驻。
        let _ = std::thread::Builder::new()
            .name("rc-drag-fail-hud".to_string())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(FAILED_HUD_DISMISS_MS));
                let rt = drag_out_runtime();
                let next_visible = {
                    let mut st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.remove_failed_record(blob_id) {
                        Some(st.visible_hud_records())
                    } else {
                        None
                    }
                };
                if let Some(records) = next_visible {
                    refresh_hud_on_main(records);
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
        let (cleanup, visible) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let info = st.cancel_transfer_with_cleanup(blob_id);
            (info, st.visible_hud_records())
        };
        if let Some((placeholder, bookmark, inbox)) = cleanup {
            cleanup_moved_placeholder_and_inbox(
                placeholder.as_deref(),
                bookmark.as_deref(),
                inbox.as_deref(),
            );
        }
        refresh_hud_on_main(visible);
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

    pub(crate) fn note_dragging_session_ended(&self, blob_ids: Vec<u64>, operation_empty: bool) {
        if !operation_empty || blob_ids.is_empty() {
            return;
        }
        let ended_at = now_epoch_ms();
        let _ = std::thread::Builder::new()
            .name("rc-drag-grace".to_string())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(FINDER_CANCEL_GRACE_MS));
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

    /// 构造 `NSDraggingItem`（小文件已就绪走直传 `NSURL`，大文件走 0ms `NSFilePromiseProvider`）。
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
        let icon = if let Some(ready) = &rec_snapshot.inbox_completed_path {
            if ready.exists() {
                let ns_path = NSString::from_str(&ready.to_string_lossy());
                let icon_img = workspace.iconForFile(&ns_path);
                icon_img.setSize(CGSize::new(48.0, 48.0));
                let file_url = NSURL::fileURLWithPath(&ns_path);
                let writer = ProtocolObject::from_ref(&*file_url);
                let item =
                    NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);
                // SAFETY: `icon_img` 为有效 `NSImage` 对象，满足 `setDraggingFrame:contents:` 契约。
                unsafe {
                    item.setDraggingFrame_contents(drag_frame, Some(icon_img.as_ref()));
                }
                return Some(item);
            }
            icon_for_filename(&workspace, &rec_snapshot.filename)
        } else {
            icon_for_filename(&workspace, &rec_snapshot.filename)
        };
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
        let _ = std::fs::remove_file(&resolved);
    }
    if let Some(orig) = placeholder {
        let _ = std::fs::remove_file(orig);
    }
    if let Some(inbox_path) = inbox {
        let _ = std::fs::remove_file(inbox_path);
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

            // 快路径 1：在查询文件名之前文件已全部到达。
            if let Some(inbox) = inbox_opt {
                if !is_placeholder {
                    let _ = std::fs::remove_file(&dest_path);
                    if std::fs::rename(&inbox, &dest_path).is_err() {
                        let _ = std::fs::copy(&inbox, &dest_path);
                        let _ = std::fs::remove_file(&inbox);
                    }
                    completion_handler.call((std::ptr::null_mut(),));
                    let rt = drag_out_runtime();
                    rt.promises
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&shared.blob_id);
                    let visible = {
                        let mut st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.remove_record(shared.blob_id);
                        st.visible_hud_records()
                    };
                    refresh_hud_on_main(visible);
                    return;
                }
                // 快路径 2：在 fileNameForType 与 writePromiseToURL 之间刚完成。
                let _ = std::fs::write(&dest_path, []);
                completion_handler.call((std::ptr::null_mut(),));
                let fallback = default_downloads_dir();
                let safe_name = sanitize_drop_filename(&shared.original_filename);
                let _ = atomic_swap_placeholder(Some(&dest_path), &inbox, &safe_name, &fallback);
                let rt = drag_out_runtime();
                rt.promises
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&shared.blob_id);
                let visible = {
                    let mut st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.remove_record(shared.blob_id);
                    st.visible_hud_records()
                };
                refresh_hud_on_main(visible);
                return;
            }

            // 流式大文件路径：<1ms 写 0 字节 `.downloading` 占位 + 采集 `minimalBookmark` 防用户移动。
            let _ = std::fs::write(&dest_path, []);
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
            let visible = {
                let st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                st.visible_hud_records()
            };
            refresh_hud_on_main(visible);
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
// 非激活悬浮进度 HUD (`NSPanel(.nonactivatingPanel)`)
// ─────────────────────────────────────────────────────────────────────────────

thread_local! {
    static TRANSFER_HUD: RefCell<Option<NonActivatingTransferHud>> = const { RefCell::new(None) };
}

struct NonActivatingTransferHud {
    panel: Retained<NSPanel>,
    bg_view: Retained<NSVisualEffectView>,
    label: Retained<NSTextField>,
}

impl NonActivatingTransferHud {
    fn new(mtm: MainThreadMarker) -> Self {
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(340.0, 74.0));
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

        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setFrame(CGRect::new(
            CGPoint::new(14.0, 10.0),
            CGSize::new(312.0, 54.0),
        ));
        label.setFont(Some(&NSFont::systemFontOfSize(11.5)));
        label.setTextColor(Some(&NSColor::whiteColor()));
        bg_view.addSubview(&label);
        panel.setContentView(Some(&bg_view));

        Self {
            panel,
            bg_view,
            label,
        }
    }

    fn update(&self, mtm: MainThreadMarker, records: &[TransferRecord]) {
        if records.is_empty() {
            self.panel.orderOut(None);
            return;
        }
        let mut lines = Vec::with_capacity(records.len());
        for rec in records {
            let pct = if rec.total_bytes > 0 {
                ((rec.received_bytes as f64 / rec.total_bytes as f64) * 100.0).min(100.0)
            } else {
                0.0
            };
            let status = match rec.phase {
                DragOutPhase::Transferring => format!(
                    "{}  {:.0}% ({}/{})",
                    rec.filename,
                    pct,
                    format_bytes_human(rec.received_bytes),
                    format_bytes_human(rec.total_bytes)
                ),
                DragOutPhase::Completed => format!("{}  已完成", rec.filename),
                DragOutPhase::Failed => format!("{}  传输失败", rec.filename),
                DragOutPhase::Cancelled => format!("{}  已取消", rec.filename),
            };
            lines.push(status);
        }
        let height = (lines.len() as f64) * 24.0 + 24.0;
        let width = 340.0;
        self.label
            .setStringValue(&NSString::from_str(&lines.join("\n")));
        self.bg_view.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(width, height),
        ));
        self.label.setFrame(CGRect::new(
            CGPoint::new(14.0, 10.0),
            CGSize::new(width - 28.0, height - 20.0),
        ));
        if let Some(screen) = NSScreen::mainScreen(mtm) {
            let vf = screen.visibleFrame();
            let frame = CGRect::new(
                CGPoint::new(
                    vf.origin.x + vf.size.width - width - 18.0,
                    vf.origin.y + vf.size.height - height - 14.0,
                ),
                CGSize::new(width, height),
            );
            self.panel.setFrame_display(frame, true);
        }
        if !self.panel.isVisible() {
            self.panel.orderFrontRegardless();
        }
    }
}

fn refresh_hud_on_main(records: Vec<TransferRecord>) {
    let block = RcBlock::new(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            TRANSFER_HUD.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let hud = borrow.get_or_insert_with(|| NonActivatingTransferHud::new(mtm));
                hud.update(mtm, &records);
            });
        }
    });
    let main_q = NSOperationQueue::mainQueue();
    // SAFETY: `block` 仅捕获可跨线程移动的 `Vec<TransferRecord>`，并在主线程执行 AppKit 更新。
    unsafe {
        main_q.addOperationWithBlock(&block);
    }
}
