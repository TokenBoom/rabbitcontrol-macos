//! 会话安全回收、并行有界断开与快捷键拦截器异步刷新辅助函数（从 `session.rs` 拆出，遵守单文件 1200 行上限）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_ui::metal_attach;
use rc_ui::session_bridge::{SessionCommand, SessionHandle};
use tauri::{AppHandle, Manager};

use crate::state::{ActiveSession, AppState};

use super::session_controls::sync_shortcut_tap_runtime;

/// 在主线程预分配硬件渲染用 `CAMetalLayer`，避免子线程创建 CALayer 触发 AppKit 竞态。
pub(crate) fn preallocate_metal_layer_for_session(
    app: &AppHandle,
    prefer_hardware: bool,
) -> Option<metal_attach::MainThreadMetalLayer> {
    if cfg!(target_os = "macos") && prefer_hardware {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let _ = app.run_on_main_thread(move || {
            let _ = tx.send(metal_attach::new_metal_layer_on_main_thread().ok());
        });
        rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
    } else {
        None
    }
}

/// 异步刷新系统快捷键拦截器（单路会话断开时绝不盲停仍在工作的其他 S1 窗口的拦截器，且不阻塞主线程）。
pub(crate) fn spawn_sync_shortcut_tap(app: &AppHandle) {
    let app_tap = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st_tap = app_tap.state::<AppState>();
        let _ = sync_shortcut_tap_runtime(&app_tap, &st_tap);
    });
}

/// 安全回收单路旧会话：若持有待挂载/已挂载的 `CAMetalLayer` 租约，先经 [`MainThreadLeaseGuard`]
/// 在主线程 `detach_layer`（期间保活底层 `MetalRenderer` 并在离开主线程时卸载至常驻后台释放线程），
/// 同时将 `ActiveSession` 直接交由后台短线程析构，绝不把 `ActiveSession` 或裸 `LayerLease` 留在主线程。
pub(crate) fn teardown_session(app: &AppHandle, mut old: ActiveSession) {
    spawn_sync_shortcut_tap(app);
    if let Some(lease) = old.layer_state.take_lease() {
        let lease = crate::main_app::MainThreadLeaseGuard::new(lease);
        let _ = app.run_on_main_thread(move || {
            metal_attach::detach_leased_layer(&lease);
        });
    }
    if let Err(err) = std::thread::Builder::new()
        .name("rc-teardown-session".into())
        .spawn(move || drop(old))
    {
        eprintln!("[rc-ui] spawn rc-teardown-session thread failed ({err}); dropping inline");
    }
}

fn detach_and_abort_arc(handle: Arc<SessionHandle>, max_wait: Duration) {
    match Arc::try_unwrap(handle) {
        Ok(h) => h.detach_and_abort(max_wait),
        Err(mut arc_h) => {
            arc_h.send(SessionCommand::Disconnect);
            let deadline = Instant::now() + max_wait;
            while Instant::now() < deadline {
                match Arc::try_unwrap(arc_h) {
                    Ok(h) => {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        h.detach_and_abort(rem);
                        return;
                    }
                    Err(still) => {
                        arc_h = still;
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
            match Arc::try_unwrap(arc_h) {
                Ok(h) => h.detach_and_abort(Duration::ZERO),
                Err(still) => {
                    let _ = std::thread::Builder::new()
                        .name("rc-session-drop".to_string())
                        .spawn(move || drop(still));
                }
            }
        }
    }
}

/// 同步等待单路旧会话发完 `Bye(Normal)` / 断开并摘除 Metal 图层（有界超时 300ms）。
pub(super) async fn teardown_session_and_wait(app: &AppHandle, mut old: ActiveSession) {
    spawn_sync_shortcut_tap(app);
    let app_bg = app.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        if let Some(lease) = old.layer_state.take_lease() {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let lease = crate::main_app::MainThreadLeaseGuard::new(lease);
            let scheduled = app_bg.run_on_main_thread(move || {
                metal_attach::detach_leased_layer(&lease);
                if let Err(err) = tx.send(lease.into_inner()) {
                    crate::main_app::drop_layer_lease_off_main_thread(err.0);
                }
            });
            let returned_lease = if scheduled.is_ok() {
                rx.recv_timeout(Duration::from_millis(500)).ok()
            } else {
                None
            };
            drop(returned_lease);
        }
        detach_and_abort_arc(old.handle, Duration::from_millis(300));
    })
    .await;
}

/// 同步有界等待单路旧会话发完 QUIC `Bye(Normal)`（用于退出前冲刷）。
pub(crate) fn teardown_session_blocking(
    app: &AppHandle,
    mut old: ActiveSession,
    max_wait: Duration,
) {
    if let Some(lease) = old.layer_state.take_lease() {
        let lease = crate::main_app::MainThreadLeaseGuard::new(lease);
        let _ = app.run_on_main_thread(move || {
            metal_attach::detach_leased_layer(&lease);
        });
    }
    detach_and_abort_arc(old.handle, max_wait);
}

/// 并行有界回收多路会话（共享同一 `max_wait` 截止时间，防止 6 路并发串行 6×300ms 卡顿，P2-2）。
pub(super) fn teardown_sessions_parallel_blocking(
    app: &AppHandle,
    sessions: Vec<ActiveSession>,
    max_wait: Duration,
) {
    if sessions.is_empty() {
        return;
    }
    let deadline = Instant::now() + max_wait;
    let mut leases = Vec::new();
    let mut handles = Vec::with_capacity(sessions.len());
    for mut old in sessions {
        if let Some(lease) = old.layer_state.take_lease() {
            leases.push(lease);
        }
        handles.push(old.handle);
    }
    if !leases.is_empty() {
        let leases: Vec<_> = leases
            .into_iter()
            .map(crate::main_app::MainThreadLeaseGuard::new)
            .collect();
        let _ = app.run_on_main_thread(move || {
            for lease in &leases {
                metal_attach::detach_leased_layer(lease);
            }
        });
    }
    let mut join_handles = Vec::with_capacity(handles.len());
    for handle in handles {
        let rem = deadline.saturating_duration_since(Instant::now());
        if let Ok(jh) = std::thread::Builder::new()
            .name("rc-session-shutdown".to_string())
            .spawn(move || detach_and_abort_arc(handle, rem))
        {
            join_handles.push(jh);
        }
    }
    for jh in join_handles {
        let _ = jh.join();
    }
}
