//! RabbitControl macOS 控制端单应用无缝窗口模式独立原生 crate（`--dock-proxy`）。
//!
//! # 设计目标与安全边界
//! - 集中承载控制端单应用模式所需的全部原生 macOS AppKit / `NSWindow` / `NSTextInputClient` /
//!   `NSFilePromiseProvider` / `UNUserNotificationCenter` / `rc-decode-vt` / `MetalRenderer` FFI，
//!   确保 `crates/rc-ui` 保持 `#![deny(unsafe_code)]` 零破戒；
//! - 绝不引入任何受限 Apple Entitlements；
//! - 遵循红队审计终版 M-P0-1 / M-P0-2 / M-P0-3：固定有界槽位 `slot0..7`、`Command::new(symlink)` 直接
//!   `posix_spawn`、`current_exe_sha256` 防自更新版本撕裂、`FD_CLOEXEC` + `kqueue(NOTE_EXIT)` 双防孤儿、
//!   `DockProxyIpcServer` 入口原子校验 `!client_locked && !watch_only` 以及通知点击防弹主窗时间窗。
//!
//! # 开源合规声明
//! 本 crate 的 `--dock-proxy` 多进程隔离架构、5B UDS 视频快路径协议、右下角品牌角标合成比例、
//! 拖拽比例吸附、弹窗屏内钳位、本地中文 IME 接入与 `NSFilePromiseProvider` 0ms 流式拖出机制
//! 参考自 MIT 协议开源项目 [onekb/OpenUU](https://github.com/onekb/OpenUU)
//! （`Copyright (c) 2026 onekb`，MIT License）。

#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

mod ipc_client;
mod ipc_proto;
mod manager_wrapper;

#[cfg(target_os = "macos")]
mod drag_drop_appkit;
#[cfg(target_os = "macos")]
mod hover_bar_appkit;
#[cfg(target_os = "macos")]
mod ime_view_appkit;
#[cfg(target_os = "macos")]
mod ime_view_helpers;
#[cfg(target_os = "macos")]
mod proxy_window_appkit;
#[cfg(target_os = "macos")]
pub mod window_pipeline;

pub mod drag_drop;
pub mod icon_compositor;
pub mod ime_view;
pub mod ipc;
pub mod manager;
pub mod notifications;
pub mod proxy_main;
pub mod proxy_window;

pub use drag_drop::{
    atomic_swap_placeholder, filter_valid_drag_in_paths, resolve_unique_destination,
    should_trigger_drag_out, DragOutCoordinatorState, DragOutItemDescriptor, DragOutPhase,
    TransferRecord, DRAG_OUT_EDGE_INSET_PT, FINDER_CANCEL_GRACE_MS, HUD_REVEAL_DEBOUNCE_MS,
    MAX_DRAG_IN_FILE_BYTES,
};
pub use icon_compositor::{
    composite_dock_icon_base64, composite_dock_icon_png, write_composited_icon_file,
    COMPOSITED_ICON_SIZE,
};
pub use ime_view::{
    compute_hover_bar_frame, compute_ime_candidate_rect, is_cmd_w_shortcut, is_non_text_control_vk,
    macos_modifiers_to_rc_bits, macos_vk_to_set1_scancode, normalize_view_point_to_u16,
    resolve_key_up_scancode, should_bypass_ime, should_hover_bar_be_visible, PressedInputTracker,
    Rect2D, HOVER_BAR_HEIGHT_PT, HOVER_BAR_TOP_INSET_PT, HOVER_BAR_WIDTH_PT, HOVER_KEEP_PADDING_PT,
    HOVER_REVEAL_CENTER_HALF_WIDTH_PT, HOVER_REVEAL_EDGE_STRIP_PT,
};
pub use ipc::{
    codec_from_wire, codec_to_wire, configure_ipc_socket_fd, decode_control_payload,
    decode_video_payload, encode_control_frame, encode_frame, encode_video_frame, fd_has_cloexec,
    resolve_socket_path, resolve_socket_path_in, set_fd_cloexec, ChannelQueue, DockProxyIpcClient,
    DockProxyIpcServer, EncodedVideoPacket, IpcClientCallbacks, IpcServerCallbacks,
    ParentToProxyControl, ParentToProxyWindowSpec, PendingBuffer, ProxyInputPayload,
    ProxyToParentControl, VideoChainBrokenCb, VideoEnqueueOutcome, VideoForwardOutcome,
    CONTROL_FRAME_KIND, IPC_FRAME_HEADER_LEN, IPC_PROTOCOL_VERSION, MAX_CHILD_READ_BYTES,
    MAX_PARENT_READ_BYTES, PENDING_CONTROL_CAP, PENDING_VIDEO_FRAMES_PER_WINDOW, SOCKET_BUF_BYTES,
    VIDEO_FLAG_KEYFRAME, VIDEO_FRAME_KIND, VIDEO_HEADER_LEN,
};
pub use manager::{
    build_proxy_app_wrapper, compute_file_sha256, current_exe_sha256,
    default_dock_proxies_cache_root, sanitize_app_title, slot_bundle_id, sweep_stale_cache_dir,
    BuiltProxyWrapper, DockProxyActionSink, DockProxyConfig, DockProxyCoordinator, DockProxyError,
    ExeShaProvider, NoopActionSink, ACTIVATE_RETRY_DELAYS_MS, MAX_DOCK_PROXY_SLOTS,
    PROXY_EXEC_NAME,
};
pub use notifications::{
    clear_notification_reopen_suppression, configure_on_launch, configure_with_coordinator,
    handle_notification_click_event, is_bundled_app, is_notification_reopen_suppressed,
    is_notification_reopen_suppressed_at, mark_notification_clicked_at,
    mark_notification_clicked_now, notifications_enabled, present_remote_notification,
    set_notifications_enabled, NotificationClickCallback, RemoteNotificationRequest,
    NOTIFICATION_REOPEN_SUPPRESS_MS,
};
pub use proxy_main::{
    cleanup_wrapper_dir_safely, parse_proxy_args, run_dock_proxy_process,
    spawn_parent_exit_watchdog, try_run_dock_proxy_from_args, ParentExitWatchdog, ProxyLaunchArgs,
};
pub use proxy_window::{
    compute_popover_frame, request_proxy_app_terminate, ResizeGuardState, WindowLevelKind,
    ASPECT_SNAP_DELAY_MS, ASPECT_SNAP_RATIO_THRESHOLD, ASPECT_SNAP_TOLERANCE_PT,
    LIVE_RESIZE_THROTTLE_MS, POPOVER_SCREEN_MARGIN_PT, POST_RESIZE_PROTECT_MS,
};
#[cfg(target_os = "macos")]
pub use window_pipeline::{
    EarlyVideoSlot, WindowDecodeQueue, EARLY_VIDEO_QUEUE_CAP, WINDOW_DECODE_QUEUE_CAP,
};
