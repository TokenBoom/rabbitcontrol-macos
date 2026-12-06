use rc_ui::metal_attach::Frame;
use rc_ui::session_bridge::LayerLease;
use tauri::{AppHandle, Manager};

use crate::state::AppState;
use crate::window::labels::WindowLabel;

/// 在主线程将离屏 `CAMetalLayer` 挂载到对应 `session-{sid}` 窗口的 `NSView`（T21 坑 2 / 多会话）。
///
/// 闭包持有 [`LayerLease`] 保活底层渲染器，并在挂载前后严格按 `(sid, handle_gen)` 二元组复核槽位：
/// - 挂载前会话已结束、断开或重连换代（`handle_gen` 不匹配）：直接跳过；
/// - 挂载失败（窗口缺失/`ns_view` 失败/`attach_layer` 报错）：回滚状态机为 `None`；
/// - 挂载期间会话被并发替换/断开：立刻 `detach_layer` 避免残留子层。
#[cfg(target_os = "macos")]
pub(crate) fn attach_layer_on_main_thread(
    app: &AppHandle,
    sid: u64,
    handle_gen: u64,
    lease: LayerLease,
    fallback_frame: Frame,
) {
    let app_for_attach = app.clone();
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
            lease.clone(),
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
    let st = app.state::<AppState>();
    if let Some(entry) = st.get_session_entry(sid) {
        let _ = entry.complete_attach_on_main_thread(handle_gen, lease, fallback_frame, false);
    }
}
