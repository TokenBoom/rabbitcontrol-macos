//! 单应用窗口鼠标悬浮、拖拽、在屏窗口快照遮挡门控与光标离窗/接管归还逻辑。
//!
//! 从 `window_router/mod.rs` 拆出以保持单文件 `<= 1,200` 行上限并保持 100% 安全 Rust。

use rc_input::MouseButton;

use super::cg_bridge::{WindowMouseEventKind, WindowMousePost};
use super::geometry::{
    is_physical_mouse_takeover, HoverOcclusionSnapshot, WindowRect, WindowTargetInfo,
    HOVER_CURSOR_RESTORE_DELAY, HOVER_OCCLUSION_CACHE_TTL, LEAVE_CURSOR_RESTORE_DELAY,
    POPOVER_RESTORE_RETRY_DELAY,
};
use super::RouterCore;

impl RouterCore {
    pub(super) fn sync_restore_worker_vd_bounds(&self) {
        if let Some(worker) = &self.restore_worker {
            worker.set_virtual_display_bounds(self.active_virtual_display_bounds());
        }
    }

    pub(super) fn record_injected_cursor_pos(&mut self, pos: (f64, f64)) {
        if let Some(worker) = &self.restore_worker {
            worker.record_injected_cursor_pos(pos);
        } else {
            self.inline_last_injected_cursor_pos = Some(pos);
            self.inline_last_injected_at = Some(self.ops.now());
        }
    }

    pub(super) fn restore_host_cursor_now_if_saved(&mut self) {
        if let Some(worker) = &self.restore_worker {
            worker.restore_now_if_saved();
            return;
        }
        self.pending_restore = None;
        let Some(saved_pos) = self.saved_host_cursor.take() else {
            return;
        };
        let last_inj = self.inline_last_injected_cursor_pos.take();
        let last_at = self.inline_last_injected_at.take();
        let now = self.ops.now();
        let vd_bounds = self.active_virtual_display_bounds();
        if !is_physical_mouse_takeover(
            self.ops.current_cursor_position(),
            last_inj,
            last_at.map(|t| now.saturating_duration_since(t)),
            vd_bounds,
        ) {
            self.ops.warp_cursor(saved_pos.0, saved_pos.1);
        }
    }

    pub(super) fn handle_pointer_leave(&mut self, window_id: u32) {
        let Some((hover_wid, hover_pid)) = self.last_hover_window else {
            return;
        };
        if hover_wid != window_id
            || self.is_any_mouse_button_down()
            || self.deferred_mouse_up.is_some()
        {
            return;
        }
        self.last_hover_window = None;
        self.last_delta_pos = None;
        self.schedule_host_cursor_restore(LEAVE_CURSOR_RESTORE_DELAY, hover_pid);
    }

    pub(super) fn is_hover_point_occluded_by_other_process(
        &mut self,
        target_pid: i32,
        px: f64,
        py: f64,
    ) -> bool {
        let now = self.ops.now();
        let snap_fresh = self.hover_occlusion_snapshot.as_ref().is_some_and(|s| {
            s.target_pid == target_pid
                && now.saturating_duration_since(s.cached_at) < HOVER_OCCLUSION_CACHE_TTL
        });
        if !snap_fresh {
            if let Some(windows) = self.ops.snapshot_onscreen_windows(target_pid) {
                self.hover_occlusion_snapshot = Some(HoverOcclusionSnapshot {
                    cached_at: now,
                    target_pid,
                    windows,
                });
            } else {
                self.hover_occlusion_snapshot = None;
                return self
                    .ops
                    .topmost_window_at_point(px, py, target_pid)
                    .is_some_and(|t| t.pid != target_pid);
            }
        }
        self.hover_occlusion_snapshot
            .as_ref()
            .and_then(|s| s.topmost_at(px, py))
            .is_some_and(|t| t.pid != target_pid)
    }

    pub(super) fn handle_mouse_move_or_drag(
        &mut self,
        target: WindowTargetInfo,
        px: f64,
        py: f64,
        vbounds: Option<WindowRect>,
    ) -> Result<(), String> {
        if let Some(drag_btn) = self.clicks.drag_button() {
            self.cancel_pending_cursor_restore();
            let qx = px.round() as i64;
            let qy = py.round() as i64;
            let (dx, dy) = match self.last_delta_pos {
                Some((prev_x, prev_y)) => (qx.saturating_sub(prev_x), qy.saturating_sub(prev_y)),
                None => (0, 0),
            };
            self.last_delta_pos = Some((qx, qy));

            // 拖拽期间严禁每 tick 调 CGWarpMouseCursorPosition；仅当物理光标意外漂出虚拟屏时纠偏。
            if let Some(vb) = vbounds {
                if vb.contains(px, py) {
                    if let Some((cur_x, cur_y)) = self.ops.current_cursor_position() {
                        if !vb.contains(cur_x, cur_y) {
                            self.ops.warp_cursor(px, py);
                        }
                    }
                }
            }

            self.ops
                .post_mouse(WindowMousePost {
                    kind: WindowMouseEventKind::Dragged,
                    button: drag_btn,
                    x: px,
                    y: py,
                    click_state: self.clicks.drag_click_state(drag_btn),
                    event_number: Some(self.clicks.event_number(drag_btn)),
                    delta_x: dx,
                    delta_y: dy,
                    modifiers: self.modifiers.cg_flags(),
                })
                .map_err(|e| format!("window mouse drag failed: {e}"))?;
            self.record_injected_cursor_pos((px, py));
            self.last_hover_window = Some((target.window_id, target.pid));

            if drag_btn == MouseButton::Left {
                if let Some(mon) = &mut self.drag_monitor {
                    let rel_x = (px - target.raw_frame.x).round() as i32;
                    let rel_y = (py - target.raw_frame.y).round() as i32;
                    let _ = mon.check_during_drag(target.window_id, rel_x, rel_y);
                }
            }
            return Ok(());
        }

        // 物理屏常规窗悬浮先执行 80ms 在屏窗口快照精确遮挡检测：被异进程遮挡时绝不抬窗、绝不泄漏 hover；
        // 虚拟屏或未遮挡物理屏均投递 MouseMoved，并按跨屏入场 warp + 3.0s 悬停兜底保活 :hover / Tooltip。
        let on_virtual_display = vbounds.is_some();
        let has_popover = target.layer > 0 || self.has_open_floating_popover_cached(target.pid);
        if !on_virtual_display
            && !has_popover
            && self.is_hover_point_occluded_by_other_process(target.pid, px, py)
        {
            return Ok(());
        }
        if has_popover || self.silent_mode || on_virtual_display {
            self.capture_host_cursor_before_warp();
        }
        let qx = px.round() as i64;
        let qy = py.round() as i64;
        let need_entry_warp = if has_popover {
            true
        } else if let Some(vb) = vbounds {
            self.ops
                .current_cursor_position()
                .is_none_or(|(cx, cy)| !vb.contains(cx, cy))
        } else {
            self.last_delta_pos.is_none()
        };
        let (dx, dy) = if need_entry_warp {
            self.ops.warp_cursor(px, py);
            self.last_delta_pos = Some((qx, qy));
            (0, 0)
        } else {
            let delta = match self.last_delta_pos {
                Some((prev_x, prev_y)) => (qx.saturating_sub(prev_x), qy.saturating_sub(prev_y)),
                None => (0, 0),
            };
            self.last_delta_pos = Some((qx, qy));
            delta
        };

        self.ops
            .post_mouse(WindowMousePost {
                kind: WindowMouseEventKind::Moved,
                button: MouseButton::Left,
                x: px,
                y: py,
                click_state: 1,
                event_number: None,
                delta_x: dx,
                delta_y: dy,
                modifiers: self.modifiers.cg_flags(),
            })
            .map_err(|e| format!("window mouse move failed: {e}"))?;
        self.record_injected_cursor_pos((px, py));
        self.last_hover_window = Some((target.window_id, target.pid));

        if has_popover {
            self.schedule_host_cursor_restore(POPOVER_RESTORE_RETRY_DELAY, target.pid);
        } else if self.silent_mode || on_virtual_display {
            self.schedule_host_cursor_restore(HOVER_CURSOR_RESTORE_DELAY, target.pid);
        }
        Ok(())
    }
}
