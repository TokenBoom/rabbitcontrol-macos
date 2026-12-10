use std::ops::Deref;
use std::sync::mpsc;
use std::sync::OnceLock;

use rc_ui::metal_attach::Frame;
use rc_ui::session_bridge::LayerLease;
use tauri::{AppHandle, Manager};

use crate::state::AppState;
use crate::window::labels::WindowLabel;

#[cfg(target_os = "macos")]
fn drop_boxed_with_autoreleasepool(item: Box<dyn Send + 'static>) {
    objc2::rc::autoreleasepool(|_| drop(item));
}

#[cfg(not(target_os = "macos"))]
fn drop_boxed_with_autoreleasepool(item: Box<dyn Send + 'static>) {
    drop(item);
}

fn lease_dropper_tx() -> Option<&'static mpsc::Sender<Box<dyn Send + 'static>>> {
    static TX: OnceLock<Option<mpsc::Sender<Box<dyn Send + 'static>>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Box<dyn Send + 'static>>();
        match std::thread::Builder::new()
            .name("rc-lease-dropper".into())
            .spawn(move || {
                while let Ok(item) = rx.recv() {
                    drop_boxed_with_autoreleasepool(item);
                }
            }) {
            Ok(_) => Some(tx),
            Err(err) => {
                eprintln!("[rc-ui] spawn rc-lease-dropper worker failed ({err})");
                None
            }
        }
    })
    .as_ref()
}

/// 将可能在析构时 `join()` 后台渲染线程或释放 Metal/ObjC 资源的对象卸载至常驻后台线程
/// `"rc-lease-dropper"`（macOS 下每次释放自动包裹安全 `autoreleasepool`，避免主线程卡顿与线程风暴）。
pub(crate) fn offload_drop_off_main_thread<T: Send + 'static>(value: T) {
    let boxed: Box<dyn Send + 'static> = Box::new(value);
    if let Some(tx) = lease_dropper_tx() {
        if let Err(mpsc::SendError(returned)) = tx.send(boxed) {
            fallback_spawn_drop(returned);
        }
    } else {
        fallback_spawn_drop(boxed);
    }
}

fn fallback_spawn_drop(item: Box<dyn Send + 'static>) {
    if let Err(err) = std::thread::Builder::new()
        .name("rc-drop-lease".into())
        .spawn(move || drop_boxed_with_autoreleasepool(item))
    {
        eprintln!("[rc-ui] spawn rc-drop-lease fallback failed ({err}); dropping inline");
    }
}

/// 将 [`LayerLease`] 卸载至非主线程释放，避免 `MetalRenderer` / `AsyncPresentWorker::drop` 阻塞 AppKit 主线程。
pub(crate) fn drop_layer_lease_off_main_thread(lease: LayerLease) {
    offload_drop_off_main_thread(lease);
}

/// 主线程 RAII 租约守卫：确保无论早退、挂载失败还是 `MustDetachNow` 摘层，离开主线程闭包时
/// 必然把 `LayerLease` 卸载至后台释放，绝不在主线程内联析构底层渲染器。
pub(crate) struct MainThreadLeaseGuard(Option<LayerLease>);

impl MainThreadLeaseGuard {
    pub(crate) fn new(lease: LayerLease) -> Self {
        Self(Some(lease))
    }

    pub(crate) fn into_inner(mut self) -> LayerLease {
        self.0
            .take()
            .expect("MainThreadLeaseGuard inner lease exists until consumed")
    }
}

impl Deref for MainThreadLeaseGuard {
    type Target = LayerLease;

    fn deref(&self) -> &Self::Target {
        self.0
            .as_ref()
            .expect("MainThreadLeaseGuard inner lease exists until drop")
    }
}

impl Drop for MainThreadLeaseGuard {
    fn drop(&mut self) {
        if let Some(lease) = self.0.take() {
            drop_layer_lease_off_main_thread(lease);
        }
    }
}

/// 在主线程将离屏 `CAMetalLayer` 挂载到对应 `session-{sid}` 窗口的 `NSView`（T21 坑 2 / 多会话）。
///
/// 闭包持有 [`MainThreadLeaseGuard`] 保活底层渲染器，并在挂载前后严格按 `(sid, handle_gen)` 二元组复核槽位：
/// - 挂载前会话已结束、断开或重连换代（`handle_gen` 不匹配）：直接跳过并后台卸载租约；
/// - 挂载失败（窗口缺失/`ns_view` 失败/`attach_layer` 报错）：回滚状态机为 `None` 并后台卸载租约；
/// - 挂载期间会话被并发替换/断开：先在主线程 `detach_leased_layer` 摘除子层，再由守卫卸载租约至后台释放。
#[cfg(target_os = "macos")]
pub(crate) fn attach_layer_on_main_thread(
    app: &AppHandle,
    sid: u64,
    handle_gen: u64,
    lease: LayerLease,
    fallback_frame: Frame,
) {
    let app_for_attach = app.clone();
    let lease = MainThreadLeaseGuard::new(lease);
    let _ = app.run_on_main_thread(move || {
        let st = app_for_attach.state::<AppState>();
        let Some(entry) = st.get_session_entry(sid) else {
            return;
        };
        let Some(effective_frame) =
            entry.should_attach_on_main_thread(handle_gen, &lease, fallback_frame)
        else {
            return;
        };

        let win_label = WindowLabel::Session(sid).to_label_string();
        let attach_ok = match app_for_attach.get_webview_window(&win_label) {
            Some(win) => {
                match rc_ui::metal_attach::attach_layer_to_window(&win, &lease, effective_frame) {
                    Ok(()) => true,
                    Err(e) => {
                        eprintln!("rc-ui: attach_layer_to_window({win_label}) 失败: {e}");
                        false
                    }
                }
            }
            None => false,
        };

        match entry.complete_attach_on_main_thread(
            handle_gen,
            (*lease).clone(),
            effective_frame,
            attach_ok,
        ) {
            crate::state::CompleteAttachOutcome::Attached {
                updated_frame: Some(latest),
            } => {
                let _ = rc_ui::metal_attach::sync_leased_layer_frame(&lease, latest);
            }
            crate::state::CompleteAttachOutcome::Attached {
                updated_frame: None,
            }
            | crate::state::CompleteAttachOutcome::Failed => {}
            crate::state::CompleteAttachOutcome::MustDetachNow => {
                rc_ui::metal_attach::detach_leased_layer(&lease);
            }
        }
    });
}

/// 非 macOS 平台占位实现：回滚待挂载状态。
#[cfg(not(target_os = "macos"))]
pub(crate) fn attach_layer_on_main_thread(
    app: &AppHandle,
    sid: u64,
    handle_gen: u64,
    lease: LayerLease,
    fallback_frame: Frame,
) {
    let lease = MainThreadLeaseGuard::new(lease);
    let st = app.state::<AppState>();
    if let Some(entry) = st.get_session_entry(sid) {
        let _ = entry.complete_attach_on_main_thread(
            handle_gen,
            (*lease).clone(),
            fallback_frame,
            false,
        );
    }
}
