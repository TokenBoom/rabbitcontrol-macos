//! RabbitControl macOS 控制端单应用无缝窗口模式独立原生 crate（`--dock-proxy`）。
//!
//! # 设计目标与安全边界
//! - 集中承载控制端单应用模式所需的全部原生 macOS AppKit / `NSWindow` / `NSTextInputClient` /
//!   `NSFilePromiseProvider` / `UNUserNotificationCenter` / `rc-decode-vt` / `MetalRenderer` FFI，
//!   确保 `crates/rc-ui` 保持 `#![deny(unsafe_code)]` 零破戒；
//! - 绝不引入任何受限 Apple Entitlements；
//! - 遵循红队审计终版 M-P0-1 / M-P0-2 / M-P0-3：固定有界槽位 `slot0..15`、`Command::new(symlink)` 直接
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
mod ipc_framing;
mod ipc_pre_route;
mod ipc_proto;
mod ipc_queue;
mod ipc_security;
mod manager_session;
mod manager_wrapper;

#[cfg(target_os = "macos")]
mod chrome_bar_appkit;
#[cfg(target_os = "macos")]
mod drag_drop_appkit;
#[cfg(target_os = "macos")]
mod drop_overlay_appkit;
#[cfg(target_os = "macos")]
mod ime_view_appkit;
#[cfg(target_os = "macos")]
mod ime_view_helpers;
#[cfg(target_os = "macos")]
mod proxy_menu_appkit;
#[cfg(target_os = "macos")]
mod proxy_window_appkit;
#[cfg(target_os = "macos")]
mod proxy_window_ops_appkit;
#[cfg(target_os = "macos")]
pub mod window_pipeline;

pub mod drag_drop;
pub mod icon_compositor;
pub mod ime_view;
pub mod ipc;
pub mod manager;
pub mod notifications;
pub mod os_lock_observer;
pub mod proxy_main;
pub mod proxy_window;

pub use drag_drop::{
    atomic_swap_placeholder, filter_valid_drag_in_paths, format_hud_detail_line,
    format_speed_human, resolve_unique_destination, should_trigger_drag_out,
    DragOutCoordinatorState, DragOutItemDescriptor, DragOutPhase, TransferRecord,
    DRAG_OUT_EDGE_INSET_PT, FINDER_CANCEL_GRACE_MS, HUD_REVEAL_DEBOUNCE_MS, MAX_DRAG_IN_FILE_BYTES,
};
pub use icon_compositor::{
    clear_composited_icon_cache, composite_dock_icon_base64, composite_dock_icon_png,
    composited_icon_cache_len, write_composited_icon_file, COMPOSITED_ICON_CACHE_CAP,
    COMPOSITED_ICON_SIZE,
};
pub use ime_view::{
    compute_hover_bar_frame, compute_ime_candidate_rect, compute_preedit_pill_frame,
    format_status_banner, ime_command_selector_to_set1_scancode, is_cmd_w_shortcut,
    is_non_text_control_vk, macos_modifiers_to_rc_bits, macos_other_mouse_button_to_rc,
    macos_raw_flags_to_rc_bits, macos_vk_to_set1_scancode, normalize_view_point_to_u16,
    resolve_key_up_scancode, resolve_modifier_flag_change, resolve_modifier_flag_change_events,
    should_bypass_ime, should_hover_bar_be_visible, should_trigger_before_paste_shortcut,
    PinchZoomAccumulator, PressedInputTracker, Rect2D, RemoteCursorKind, HOVER_BAR_HEIGHT_PT,
    HOVER_BAR_TOP_INSET_PT, HOVER_BAR_WIDTH_PT, HOVER_KEEP_PADDING_PT,
    HOVER_REVEAL_CENTER_HALF_WIDTH_PT, HOVER_REVEAL_EDGE_STRIP_PT, PINCH_ZOOM_THRESHOLD,
};
pub use ipc::{
    codec_from_wire, codec_to_wire, configure_ipc_socket_fd, constant_time_eq,
    decode_control_payload, decode_video_payload, encode_control_frame, encode_frame,
    encode_video_frame, encode_video_frame_parts, ensure_private_socket_dir, fd_has_cloexec,
    generate_auth_token, resolve_socket_path, resolve_socket_path_in, set_fd_cloexec,
    sweep_default_temp_artifacts, sweep_stale_socket_files, sweep_stale_temp_artifacts,
    verify_peer_credentials, ChannelQueue, ClientTxQueue, DockProxyIpcClient, DockProxyIpcServer,
    EncodedVideoPacket, IpcClientCallbacks, IpcServerCallbacks, ParentToProxyControl,
    ParentToProxyWindowSpec, PendingBuffer, ProxyInputPayload, ProxySecurityState,
    ProxyToParentControl, SessionVideoChainBrokenCb, VideoChainBrokenCb, VideoEnqueueOutcome,
    VideoForwardOutcome, CHILD_CONTROL_QUEUE_CAP, CONTROL_FRAME_KIND, IPC_FRAME_HEADER_LEN,
    IPC_PROTOCOL_VERSION, MAX_CHILD_READ_BYTES, MAX_PARENT_READ_BYTES, PENDING_CONTROL_CAP,
    PENDING_VIDEO_FRAMES_PER_WINDOW, PRE_HELLO_READ_TIMEOUT, RC_DOCK_PROXY_AUTH_TOKEN_ENV,
    SOCKET_BUF_BYTES, VIDEO_FLAG_KEYFRAME, VIDEO_FRAME_KIND, VIDEO_HEADER_LEN,
};
pub use manager::{
    build_proxy_app_wrapper, compute_file_sha256, current_exe_sha256, decode_proxy_key,
    default_dock_proxies_cache_root, encode_proxy_key, file_stat_fingerprint, sanitize_app_title,
    slot_bundle_id, sweep_stale_cache_dir, BuiltProxyWrapper, DockProxyActionSink, DockProxyConfig,
    DockProxyCoordinator, DockProxyError, ExeShaProvider, NoopActionSink, ACTIVATE_RETRY_DELAYS_MS,
    DEFAULT_SESSION_ID, MAX_APP_METADATA_ENTRIES, MAX_DOCK_PROXY_SLOTS,
    PRE_HELLO_HANDSHAKE_TIMEOUT, PROXY_EXEC_NAME,
};
pub use notifications::{
    clear_notification_reopen_suppression, configure_on_launch, configure_on_launch_for_sessions,
    configure_with_coordinator, configure_with_coordinator_and_fallback,
    configure_with_coordinator_for_sessions, handle_notification_click_event,
    handle_notification_click_event_for_session, is_bundled_app, is_notification_reopen_suppressed,
    is_notification_reopen_suppressed_at, mark_notification_clicked_at,
    mark_notification_clicked_now, notifications_enabled, present_remote_notification,
    set_notifications_enabled, set_unopened_app_click_callback,
    set_unopened_app_click_callback_for_sessions, NotificationClickCallback,
    RemoteNotificationRequest, SessionNotificationClickCallback, NOTIFICATION_REOPEN_SUPPRESS_MS,
};
pub use os_lock_observer::{
    classify_os_lock_notification, resolve_os_lock_notification, OsLockCallback,
    OsLockNotificationAction, OsLockObserver,
};
pub use proxy_main::{
    cleanup_wrapper_dir_safely, parse_proxy_args, run_dock_proxy_process,
    spawn_parent_exit_watchdog, try_run_dock_proxy_from_args, ParentExitWatchdog, ProxyLaunchArgs,
};
pub use proxy_window::{
    apply_popover_content_inset, clamp_normal_window_frame,
    clamp_normal_window_frame_top_left_anchored, compute_clamped_initial_resize_target,
    compute_initial_normal_window_frame, compute_normal_video_size_from_content,
    compute_popover_frame, compute_popover_frame_with_inset,
    compute_standalone_popover_inset_frame, effective_macos_window_level,
    format_remote_top_bar_title, request_proxy_app_terminate,
    should_skip_redundant_normal_set_frame, ResizeGuardState, WindowLevelKind,
    ASPECT_SNAP_DELAY_MS, ASPECT_SNAP_FALLBACK_DELAY_MS, ASPECT_SNAP_RATIO_THRESHOLD,
    ASPECT_SNAP_TOLERANCE_PT, LIVE_RESIZE_THROTTLE_MS, NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT,
    NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT, POPOVER_MIN_SIZE_PT, POPOVER_SCREEN_MARGIN_PT,
    POST_RESIZE_PROTECT_MS, REMOTE_TOP_BAR_HEIGHT_PT,
};
#[cfg(target_os = "macos")]
pub use window_pipeline::{
    EarlyVideoCache, EarlyVideoSlot, WindowDecodeQueue, EARLY_VIDEO_MAX_WINDOWS,
    EARLY_VIDEO_QUEUE_CAP, EARLY_VIDEO_TTL, WINDOW_DECODE_QUEUE_CAP,
};
