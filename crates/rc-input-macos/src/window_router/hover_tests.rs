//! 单应用窗口鼠标悬浮（物理屏遮挡快照、虚拟屏跨屏入场 warp、分级归还、防乱序 Sync 离窗、
//! 关窗 120ms 收紧与本地物理鼠接管保护）确定性回归单元测试。

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_input::{InputEvent, MouseButton};

use super::cg_bridge::{
    KeyPostTarget, TargetFocusStatus, WindowMouseEventKind, WindowMousePost, WindowScrollPost,
    WindowSystemOps,
};
use super::geometry::{
    CursorRestoreWorker, HOVER_CURSOR_RESTORE_DELAY, HOVER_OCCLUSION_CACHE_TTL,
    LEAVE_CURSOR_RESTORE_DELAY, PHYSICAL_MOUSE_SETTLE_WINDOW,
};
use super::{MacosWindowInputRouter, WindowRect, WindowTargetInfo};
use crate::error::InputError;

#[derive(Default)]
struct HoverOpsState {
    windows: HashMap<u32, WindowTargetInfo>,
    onscreen_snapshot: Option<Vec<WindowTargetInfo>>,
    snapshot_calls: usize,
    cursor: (f64, f64),
    warps: Vec<(f64, f64)>,
    moves: Vec<(f64, f64, i64, i64)>,
    raises: usize,
    now: Option<Instant>,
}

#[derive(Clone)]
struct HoverFakeOps {
    state: Arc<Mutex<HoverOpsState>>,
}

impl HoverFakeOps {
    fn new(cursor: (f64, f64)) -> Self {
        Self {
            state: Arc::new(Mutex::new(HoverOpsState {
                cursor,
                now: Some(Instant::now()),
                ..HoverOpsState::default()
            })),
        }
    }

    fn insert_window(&self, info: WindowTargetInfo) {
        self.state
            .lock()
            .unwrap()
            .windows
            .insert(info.window_id, info);
    }

    fn remove_window(&self, wid: u32) {
        self.state.lock().unwrap().windows.remove(&wid);
    }

    fn set_onscreen_snapshot(&self, list: Vec<WindowTargetInfo>) {
        self.state.lock().unwrap().onscreen_snapshot = Some(list);
    }

    fn set_cursor(&self, x: f64, y: f64) {
        self.state.lock().unwrap().cursor = (x, y);
    }

    fn advance(&self, d: Duration) -> Instant {
        let mut st = self.state.lock().unwrap();
        let next = st.now.unwrap() + d;
        st.now = Some(next);
        next
    }

    fn current_now(&self) -> Instant {
        self.state.lock().unwrap().now.unwrap()
    }
}

impl WindowSystemOps for HoverFakeOps {
    fn resolve_window(&self, window_id: u32) -> Option<WindowTargetInfo> {
        self.state.lock().unwrap().windows.get(&window_id).copied()
    }

    fn topmost_window_at_point(
        &self,
        x: f64,
        y: f64,
        _target_pid: i32,
    ) -> Option<WindowTargetInfo> {
        self.state
            .lock()
            .unwrap()
            .onscreen_snapshot
            .as_ref()
            .and_then(|v| v.iter().copied().find(|w| w.raw_frame.contains(x, y)))
    }

    fn snapshot_onscreen_windows(&self, _target_pid: i32) -> Option<Vec<WindowTargetInfo>> {
        let mut st = self.state.lock().unwrap();
        st.snapshot_calls += 1;
        st.onscreen_snapshot.clone()
    }

    fn target_app_has_open_floating_popover(&self, _pid: i32) -> bool {
        false
    }

    fn virtual_display_bounds(&self, _display_id: u32) -> Option<WindowRect> {
        None
    }

    fn main_display_bounds(&self) -> WindowRect {
        WindowRect::new(0.0, 0.0, 1920.0, 1080.0)
    }

    fn current_cursor_position(&self) -> Option<(f64, f64)> {
        Some(self.state.lock().unwrap().cursor)
    }

    fn warp_cursor(&mut self, x: f64, y: f64) {
        let mut st = self.state.lock().unwrap();
        st.cursor = (x, y);
        st.warps.push((x, y));
    }

    fn raise_window_for_pid(
        &mut self,
        _pid: i32,
        _window_id: u32,
        _raw_frame: WindowRect,
        _layer: i32,
    ) -> bool {
        self.state.lock().unwrap().raises += 1;
        true
    }

    fn activate_and_focus_specific_window(
        &mut self,
        _pid: i32,
        _window_id: u32,
        _raw_frame: WindowRect,
        _layer: i32,
    ) -> TargetFocusStatus {
        TargetFocusStatus::TargetWindowFocused
    }

    fn close_specific_remote_window(
        &mut self,
        _pid: i32,
        _window_id: u32,
        _raw_frame: WindowRect,
        _layer: i32,
    ) -> bool {
        true
    }

    fn settle_sleep(&mut self, _duration: Duration) {}

    fn post_mouse(&mut self, req: WindowMousePost) -> Result<(), InputError> {
        let mut st = self.state.lock().unwrap();
        st.cursor = (req.x, req.y);
        if req.kind == WindowMouseEventKind::Moved {
            st.moves.push((req.x, req.y, req.delta_x, req.delta_y));
        }
        Ok(())
    }

    fn post_scroll(&mut self, _req: WindowScrollPost) -> Result<(), InputError> {
        Ok(())
    }

    fn post_key(
        &mut self,
        _keycode: u16,
        _pressed: bool,
        _is_modifier: bool,
        _flags: u64,
        _target: KeyPostTarget,
    ) -> Result<(), InputError> {
        Ok(())
    }

    fn post_unicode_utf16(
        &mut self,
        _utf16_chunk: &[u16],
        _target: KeyPostTarget,
    ) -> Result<(), InputError> {
        Ok(())
    }

    fn now(&self) -> Instant {
        self.state.lock().unwrap().now.unwrap()
    }
}

#[test]
fn physical_screen_hover_uses_exact_80ms_occlusion_snapshot_and_never_raises() {
    let ops = HoverFakeOps::new((20.0, 20.0));
    let target = WindowTargetInfo {
        window_id: 10,
        pid: 100,
        raw_frame: WindowRect::new(100.0, 100.0, 400.0, 400.0),
        layer: 0,
    };
    let cover = WindowTargetInfo {
        window_id: 20,
        pid: 200,
        raw_frame: WindowRect::new(300.0, 100.0, 200.0, 400.0),
        layer: 0,
    };
    ops.insert_window(target);
    ops.set_onscreen_snapshot(vec![cover, target]);

    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 1) 右半区（x=400）被异进程 cover 遮挡 -> 静默丢弃、绝不抬窗。
    router
        .inject_window_input(10, InputEvent::MouseMove { x: 49152, y: 32768 })
        .unwrap();
    {
        let st = ops.state.lock().unwrap();
        assert_eq!(st.moves.len(), 0);
        assert_eq!(st.raises, 0);
        assert_eq!(st.snapshot_calls, 1);
    }

    // 2) 左半区未遮挡（x=200，距边界仅 100pt）-> 复用同 80ms 快照（snapshot_calls 仍为 1），精确投递并排程 3000ms 兜底归还。
    ops.advance(Duration::from_millis(16));
    router
        .inject_window_input(10, InputEvent::MouseMove { x: 16384, y: 32768 })
        .unwrap();
    {
        let st = ops.state.lock().unwrap();
        assert_eq!(st.moves.len(), 1);
        assert_eq!(st.warps.len(), 1);
        assert_eq!(st.snapshot_calls, 1);
    }
    let due = router.pending_cursor_restore().unwrap().due_at;
    assert_eq!(due, ops.current_now() + HOVER_CURSOR_RESTORE_DELAY);

    // 3) 80ms 后 TTL 到期刷新一次快照；移回被遮挡点立刻拦截。
    ops.advance(HOVER_OCCLUSION_CACHE_TTL + Duration::from_millis(5));
    router
        .inject_window_input(10, InputEvent::MouseMove { x: 49152, y: 32768 })
        .unwrap();
    {
        let st = ops.state.lock().unwrap();
        assert_eq!(st.moves.len(), 1);
        assert_eq!(st.snapshot_calls, 2);
    }
}

#[test]
fn virtual_display_hover_entry_warps_once_handles_out_of_order_sync_and_closed_window() {
    let ops = HoverFakeOps::new((80.0, 90.0));
    let main_win = WindowTargetInfo {
        window_id: 100,
        pid: 500,
        raw_frame: WindowRect::new(2100.0, 100.0, 800.0, 600.0),
        layer: 0,
    };
    let menu_win = WindowTargetInfo {
        window_id: 101,
        pid: 500,
        raw_frame: WindowRect::new(2200.0, 150.0, 160.0, 140.0),
        layer: 101,
    };
    ops.insert_window(main_win);
    ops.insert_window(menu_win);

    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);
    router.set_virtual_display_bounds_override(Some(WindowRect::new(2000.0, 0.0, 1920.0, 1080.0)));

    // 1) 从物理屏 (80, 90) 首次进入虚拟屏主窗 -> 必须先跨屏 warp 一次，入场 delta=(0,0)，调度 3000ms 悬停归还。
    router
        .inject_window_input(100, InputEvent::MouseMove { x: 16384, y: 16384 })
        .unwrap();
    // 虚拟屏内部第二次移动 -> 光标已在虚拟屏内，不再重复 warp！
    router
        .inject_window_input(100, InputEvent::MouseMove { x: 32768, y: 32768 })
        .unwrap();
    {
        let st = ops.state.lock().unwrap();
        assert_eq!(
            st.warps.len(),
            1,
            "仅入场跨屏 warp 一次，同屏移动零额外 warp"
        );
        assert_eq!(st.moves.len(), 2);
        assert_eq!((st.moves[0].2, st.moves[0].3), (0, 0));
    }
    assert_eq!(
        router.pending_cursor_restore().unwrap().due_at,
        ops.current_now() + HOVER_CURSOR_RESTORE_DELAY
    );

    // 2) 移入子菜单 (101)，随后乱序到达父窗 (100) 的 Sync 离窗信号 -> 必须忽略，不得把 350ms/3000ms 错改成 120ms！
    router
        .inject_window_input(101, InputEvent::MouseMove { x: 32768, y: 32768 })
        .unwrap();
    let due_before_stale_sync = router.pending_cursor_restore().unwrap().due_at;
    router.inject_window_input(100, InputEvent::Sync).unwrap();
    assert_eq!(
        router.pending_cursor_restore().unwrap().due_at,
        due_before_stale_sync,
        "乱序父窗 Sync 绝不可干扰子菜单当前悬停归还计划"
    );

    // 3) 即使菜单窗口 (101) 已从 CGWindow 消失，Sync(101) 仍能在 resolve_window 之前命中并收紧为 120ms 归还。
    ops.remove_window(101);
    router.inject_window_input(101, InputEvent::Sync).unwrap();
    assert_eq!(
        router.pending_cursor_restore().unwrap().due_at,
        ops.current_now() + LEAVE_CURSOR_RESTORE_DELAY
    );

    // 4) 即使光标仍在虚拟屏上偏离 >8pt，也绝不误判为物理鼠接管 -> 到期必须正常归还到物理屏 (80, 90)。
    ops.set_cursor(2600.0, 500.0);
    let at_leave = ops.advance(LEAVE_CURSOR_RESTORE_DELAY);
    assert!(router.poll_cursor_restore_at(at_leave));
    assert_eq!(ops.state.lock().unwrap().cursor, (80.0, 90.0));
}

#[test]
fn remove_window_state_tightens_restore_and_physical_mouse_takeover_aborts_yank() {
    let ops = HoverFakeOps::new((40.0, 50.0));
    let win = WindowTargetInfo {
        window_id: 77,
        pid: 700,
        raw_frame: WindowRect::new(200.0, 200.0, 400.0, 300.0),
        layer: 0,
    };
    ops.insert_window(win);
    ops.set_onscreen_snapshot(vec![win]);

    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);
    router
        .inject_window_input(77, InputEvent::MouseMove { x: 32768, y: 32768 })
        .unwrap();
    assert_eq!(
        router.pending_cursor_restore().unwrap().due_at,
        ops.current_now() + HOVER_CURSOR_RESTORE_DELAY
    );

    // 1) 关闭当前悬停窗口 -> remove_window_state 自动将 3000ms 收紧为 120ms。
    router.remove_window_state(77);
    assert_eq!(
        router.pending_cursor_restore().unwrap().due_at,
        ops.current_now() + LEAVE_CURSOR_RESTORE_DELAY
    );

    // 2) 宿主机本地用户在 40ms 后主动移动物理鼠标离开 >8pt -> 归还必须中止，绝不倒拉回 (40, 50)！
    ops.advance(PHYSICAL_MOUSE_SETTLE_WINDOW + Duration::from_millis(10));
    ops.set_cursor(900.0, 700.0);
    let due = ops.advance(LEAVE_CURSOR_RESTORE_DELAY);
    assert!(!router.poll_cursor_restore_at(due));
    assert_eq!(ops.state.lock().unwrap().cursor, (900.0, 700.0));

    // 3) 会话退场 release_all_held_inputs(None) 立即归还宿主机光标（无物理鼠接管时）。
    router
        .inject_window_input(77, InputEvent::MouseMove { x: 32768, y: 32768 })
        .unwrap();
    router.release_all_held_inputs(None);
    assert_eq!(ops.state.lock().unwrap().cursor, (900.0, 700.0));
}

#[test]
fn cursor_restore_worker_generation_cas_prevents_stale_warp_during_popover_check() {
    let warp_count = Arc::new(AtomicUsize::new(0));
    let warp_c = Arc::clone(&warp_count);
    let worker = CursorRestoreWorker::spawn_with_cursor_hook(
        Box::new(|_pid| {
            // 模拟锁外慢速 CGWindowList 查询
            std::thread::sleep(Duration::from_millis(40));
            false
        }),
        Arc::new(move |_x, _y| {
            warp_c.fetch_add(1, Ordering::AcqRel);
        }),
        Arc::new(|| Some((300.0, 300.0))),
    );
    worker.cancel_and_capture_saved_cursor((50.0, 50.0), true);
    worker.record_injected_cursor_pos((300.0, 300.0));
    worker.schedule_from_saved(Instant::now() + Duration::from_millis(10), 123);

    // 等待后台线程进入 has_popover 锁外 I/O，随后在主线注入新点击（递增 generation）
    std::thread::sleep(Duration::from_millis(20));
    worker.set_mouse_down(true);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        warp_count.load(Ordering::Acquire),
        0,
        "锁外查询期间若发生新点击/输入，generation CAS 必须拦截过期归还"
    );
    worker.set_mouse_down(false);
    let _ = MouseButton::Left;
}

#[test]
fn production_close_sequence_tightens_hover_and_prevents_virtual_display_stranding() {
    let ops = HoverFakeOps::new((60.0, 70.0));
    let vd = WindowRect::new(1920.0, 0.0, 1920.0, 1080.0);
    let win = WindowTargetInfo {
        window_id: 88,
        pid: 800,
        raw_frame: WindowRect::new(2020.0, 100.0, 600.0, 400.0),
        layer: 0,
    };
    ops.insert_window(win);
    ops.set_onscreen_snapshot(vec![win]);

    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);
    router.set_virtual_display_bounds_override(Some(vd));
    // 1) 悬停后走生产关窗顺序：先 release_all_held_inputs(Some(wid)) 再 remove_window_state(wid)
    router
        .inject_window_input(88, InputEvent::MouseMove { x: 32768, y: 32768 })
        .unwrap();
    assert_eq!(
        router.pending_cursor_restore().unwrap().due_at,
        ops.current_now() + HOVER_CURSOR_RESTORE_DELAY
    );
    router.release_all_held_inputs(Some(88));
    router.remove_window_state(88);
    assert_eq!(
        router.pending_cursor_restore().unwrap().due_at,
        ops.current_now() + LEAVE_CURSOR_RESTORE_DELAY,
        "生产关窗顺序必须将 3000ms 悬停归还收紧为 120ms"
    );
    let at_leave = ops.advance(LEAVE_CURSOR_RESTORE_DELAY);
    assert!(router.poll_cursor_restore_at(at_leave));
    assert_eq!(ops.state.lock().unwrap().cursor, (60.0, 70.0));

    // 2) 虚拟屏窗口按压/拖拽中途被关闭（MouseDown 期间关窗）：不得永久滞留虚拟屏！
    router
        .inject_window_input(
            88,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    assert!(
        router.pending_cursor_restore().is_none(),
        "按压期间 pending 归还被挂起"
    );
    // 模拟窗口真正从 CGWindowList 消失（resolve_window 返回 None，合成 MouseUp 落到 main_display_bounds().center()）
    ops.advance(PHYSICAL_MOUSE_SETTLE_WINDOW + Duration::from_millis(10));
    ops.remove_window(88);
    router.release_all_held_inputs(Some(88));
    router.remove_window_state(88);
    assert_eq!(
        router.pending_cursor_restore().unwrap().due_at,
        ops.current_now() + LEAVE_CURSOR_RESTORE_DELAY,
        "按压中关窗释放按键后必须立刻排程 120ms 归还，杜绝虚拟屏永久滞留"
    );
    let at_close = ops.advance(LEAVE_CURSOR_RESTORE_DELAY);
    assert!(
        router.poll_cursor_restore_at(at_close),
        "合成 MouseUp 落到主屏中心后须记录注入坐标，不得误判为物理鼠接管导致归还中止"
    );
    assert_eq!(ops.state.lock().unwrap().cursor, (60.0, 70.0));
}

#[test]
fn host_physical_mouse_takeover_during_3s_hover_refreshes_saved_cursor() {
    let ops = HoverFakeOps::new((50.0, 50.0));
    let win = WindowTargetInfo {
        window_id: 99,
        pid: 900,
        raw_frame: WindowRect::new(200.0, 200.0, 400.0, 300.0),
        layer: 0,
    };
    ops.insert_window(win);
    ops.set_onscreen_snapshot(vec![win]);

    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);
    // t=0: 远端悬浮在 (400, 350)，保存宿主机初始光标 (50, 50)
    router
        .inject_window_input(99, InputEvent::MouseMove { x: 32768, y: 32768 })
        .unwrap();

    // t=500ms: 宿主机本地用户在 3s 悬停窗口内主动将物理鼠标移动到 (900, 700)
    ops.advance(Duration::from_millis(500));
    ops.set_cursor(900.0, 700.0);

    // t=800ms: 控制端再次触发交互（滚轮）-> 应将 saved_host_cursor 刷新为 (900, 700)，到期归还至新位置而非倒拉回 (50, 50)
    ops.advance(Duration::from_millis(300));
    router
        .inject_window_input(
            99,
            InputEvent::MouseWheel {
                delta: 1,
                horizontal: false,
            },
        )
        .unwrap();
    let due = router.pending_cursor_restore().unwrap().due_at;
    let wait = due.saturating_duration_since(ops.current_now());
    let now_due = ops.advance(wait);
    assert!(router.poll_cursor_restore_at(now_due));
    assert_eq!(
        ops.state.lock().unwrap().cursor,
        (900.0, 700.0),
        "宿主用户接管后的新物理鼠位置必须刷新 saved_host_cursor，避免归还时倒拉回旧坐标"
    );
}
