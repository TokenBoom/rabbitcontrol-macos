//! macOS 窗口安全缩放、聚焦、安全关窗与虚拟屏迁移/救窗原生实现（由 [`super`] 挂载）。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use super::{
    current_close_queue_generation, default_rescue_journal_path, is_close_generation_current,
    is_untitled_or_preview_singleton_title, is_window_on_display,
    migrate_app_windows_with_primary_guard, plan_rescue_placement, plan_window_resize,
    read_rescue_journal, write_rescue_journal_atomic, MigratedWindowRecord, RescueOutcome,
    ResizePlan, CLOSE_QUEUE_GENERATION,
};
use crate::window_mode::ax_lookup::{self, AxRect};
use crate::window_mode::catalog;

const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;
const K_CG_HID_EVENT_TAP: u32 = 0;
const K_VK_ESCAPE: u16 = 53;
const K_VK_W: u16 = 13;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> *mut c_void;
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// 跟踪已迁入虚拟屏的窗口 `window_id -> MigratedWindowRecord`，同步落盘崩溃恢复日志。
static MIGRATED_WINDOWS: OnceLock<Mutex<HashMap<u32, MigratedWindowRecord>>> = OnceLock::new();

fn migrated_lock() -> &'static Mutex<HashMap<u32, MigratedWindowRecord>> {
    MIGRATED_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn persist_migrated_journal(map: &HashMap<u32, MigratedWindowRecord>) {
    if cfg!(test) {
        return;
    }
    let mut records: Vec<MigratedWindowRecord> = map.values().cloned().collect();
    records.sort_by_key(|r| r.window_id);
    if let Err(err) = write_rescue_journal_atomic(&default_rescue_journal_path(), &records) {
        tracing::warn!("持久化虚拟屏救窗恢复日志失败: {err}");
    }
}

/// 同步清空 `rc-capture-macos`（400ms）与 `rc-platform-macos`（500ms）两套 `SCShareableContent` 缓存，
/// 杜绝窗口迁入/救出虚拟屏后立即开流或拓扑轮询命中旧 1× 快照；全程零 `sleep`、不持有 `MIGRATED_WINDOWS` 锁。
fn invalidate_all_sck_window_caches() {
    rc_capture_macos::invalidate_window_shareable_content_cache();
    crate::window_mode::sck_cache::invalidate_shareable_content_cache();
}

fn post_key_combo(keycode: u16, flags: u64) -> bool {
    // SAFETY: 公开 CoreGraphics 键盘事件 API；创建非空后配对 `CFRelease`。
    unsafe {
        let down = CGEventCreateKeyboardEvent(std::ptr::null(), keycode, true);
        let up = CGEventCreateKeyboardEvent(std::ptr::null(), keycode, false);
        if down.is_null() || up.is_null() {
            if !down.is_null() {
                CFRelease(down.cast());
            }
            if !up.is_null() {
                CFRelease(up.cast());
            }
            return false;
        }
        if flags != 0 {
            CGEventSetFlags(down, flags);
            CGEventSetFlags(up, flags);
        }
        CGEventPost(K_CG_HID_EVENT_TAP, down);
        std::thread::sleep(Duration::from_millis(16));
        CGEventPost(K_CG_HID_EVENT_TAP, up);
        CFRelease(down.cast());
        CFRelease(up.cast());
        true
    }
}

fn online_display_rects() -> (Vec<AxRect>, HashMap<u32, AxRect>, AxRect) {
    let displays = rc_capture_macos::list_online_displays();
    let mut physical = Vec::new();
    let mut virtuals = HashMap::new();
    let mut main_rect = AxRect::new(0.0, 0.0, 1440.0, 900.0);
    for d in displays {
        let r = AxRect::new(
            d.origin_x,
            d.origin_y,
            f64::from(d.width),
            f64::from(d.height),
        );
        if d.is_virtual {
            virtuals.insert(d.id, r);
        } else {
            if d.is_main {
                main_rect = r;
            }
            physical.push(r);
        }
    }
    if physical.is_empty() {
        physical.push(main_rect);
    }
    (physical, virtuals, main_rect)
}

fn containing_display_for_rect(frame: AxRect) -> Option<AxRect> {
    let displays = rc_capture_macos::list_online_displays();
    for d in &displays {
        let r = AxRect::new(
            d.origin_x,
            d.origin_y,
            f64::from(d.width),
            f64::from(d.height),
        );
        if is_window_on_display(frame, r) {
            return Some(r);
        }
    }
    displays.into_iter().find(|d| d.is_main).map(|d| {
        AxRect::new(
            d.origin_x,
            d.origin_y,
            f64::from(d.width),
            f64::from(d.height),
        )
    })
}

/// 通过 AX 安全调整远端窗口尺寸与可选位置。
pub fn resize_window(
    window_id: u32,
    width: u32,
    height: u32,
    x: Option<i32>,
    y: Option<i32>,
) -> Result<(), String> {
    if !ax_lookup::ax_is_process_trusted() {
        return Err("缺少 macOS 辅助功能权限，无法调整窗口尺寸".to_string());
    }
    let info = ax_lookup::cg_window_info_single(window_id)
        .ok_or_else(|| format!("未找到目标窗口 wid={window_id}"))?;
    let ax_el = ax_lookup::find(info.owner_pid, window_id, Some(info.bounds))
        .ok_or_else(|| format!("无法通过 AX 精确匹配窗口 wid={window_id}"))?;
    let current = ax_lookup::frame(&ax_el).unwrap_or(info.bounds);
    let settable = ax_lookup::is_size_settable(&ax_el);
    let disp = containing_display_for_rect(current);

    match plan_window_resize(info.layer, settable, current, width, height, x, y, disp)? {
        ResizePlan::NoOp => Ok(()),
        ResizePlan::Apply {
            move_position_first,
            set_size: (tw, th),
        } => {
            if let Some((tx, ty)) = move_position_first {
                let _ = ax_lookup::set_position(&ax_el, tx, ty);
            }
            if !ax_lookup::set_size(&ax_el, tw, th) {
                return Err(format!("AX 设置窗口尺寸失败 wid={window_id}"));
            }
            Ok(())
        }
    }
}

/// 激活所属应用并置前指定窗口。
pub fn focus_window(window_id: u32) -> Result<(), String> {
    let info = ax_lookup::cg_window_info_single(window_id)
        .ok_or_else(|| format!("未找到目标窗口 wid={window_id}"))?;
    ax_lookup::activate_process(info.owner_pid, window_id);
    if ax_lookup::ax_is_process_trusted() {
        if let Some(ax_el) = ax_lookup::find(info.owner_pid, window_id, Some(info.bounds)) {
            ax_lookup::raise(&ax_el);
        }
    }
    Ok(())
}

static CLOSE_QUEUE_WORKER: OnceLock<AsyncWindowCloseQueue> = OnceLock::new();

type CloseQueueShared = Arc<(Mutex<VecDeque<(u64, u32)>>, Condvar)>;

struct AsyncWindowCloseQueue {
    queue: CloseQueueShared,
}

impl AsyncWindowCloseQueue {
    fn global() -> &'static Self {
        CLOSE_QUEUE_WORKER.get_or_init(|| {
            let queue = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
            let bg = Arc::clone(&queue);
            let _ = std::thread::Builder::new()
                .name("rc-win-close-worker".to_string())
                .spawn(move || {
                    let (lock, cvar) = &*bg;
                    loop {
                        let item = {
                            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                            while guard.is_empty() {
                                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                            }
                            guard.pop_front()
                        };
                        if let Some((gen, wid)) = item {
                            if is_close_generation_current(gen) {
                                let _ = close_window_safely_blocking(wid, gen);
                            }
                        }
                    }
                });
            Self { queue }
        })
    }

    fn enqueue(&self, window_id: u32) {
        let gen = current_close_queue_generation();
        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.iter().any(|&(g, w)| g == gen && w == window_id) {
            if guard.len() >= 64 {
                guard.pop_front();
            }
            guard.push_back((gen, window_id));
            cvar.notify_one();
        }
    }

    fn clear_stale(&self, current_gen: u64) {
        let (lock, _) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|&(g, _)| g == current_gen);
    }
}

/// 递增异步关窗队列会话代数并清空旧会话排队项，防止抢占后控制端 A 的延迟 `Cmd+W` 落入控制端 B 会话。
pub fn bump_close_queue_generation() -> u64 {
    let next = CLOSE_QUEUE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    if let Some(worker) = CLOSE_QUEUE_WORKER.get() {
        worker.clear_stale(next);
    }
    next
}

/// 异步安全关闭单个远端窗口（P1-10：立即入队至独立后台工作线程，绝不在媒体主循环同步睡眠 ~492ms）。
pub fn close_window_safely(window_id: u32) -> Result<bool, String> {
    if !ax_lookup::ax_is_process_trusted() {
        return Err("缺少 macOS 辅助功能权限，无法安全关闭窗口".to_string());
    }
    AsyncWindowCloseQueue::global().enqueue(window_id);
    Ok(true)
}

/// 后台工作线程执行的安全关窗状态机（无边框预览窗先 `Esc` → `AXCloseButton` → 严检 `kAXFocusedWindow == wid` 才允许 `Cmd+W`；
/// 每次按键前复核会话代号，被抢占时立即中止）。
fn close_window_safely_blocking(window_id: u32, generation: u64) -> Result<bool, String> {
    if !is_close_generation_current(generation) {
        return Ok(false);
    }
    let Some(info) = ax_lookup::cg_window_info_single(window_id) else {
        return Ok(true);
    };
    let Some(ax_el) = ax_lookup::find(info.owner_pid, window_id, Some(info.bounds)) else {
        return Ok(false);
    };

    let has_close_btn = ax_lookup::has_close_button(&ax_el);
    let title = ax_lookup::title(&ax_el).unwrap_or_else(|| info.name.clone());
    let is_borderless_preview = !has_close_btn
        && (info.layer > 0 || is_untitled_or_preview_singleton_title(&title, &info.owner_name));

    if is_borderless_preview {
        ax_lookup::activate_process(info.owner_pid, window_id);
        ax_lookup::raise(&ax_el);
        std::thread::sleep(Duration::from_millis(40));
        if !is_close_generation_current(generation) {
            return Ok(false);
        }
        if post_key_combo(K_VK_ESCAPE, 0) {
            std::thread::sleep(Duration::from_millis(160));
            if !ax_lookup::is_window_on_screen(window_id) {
                return Ok(true);
            }
        }
    }

    if !is_close_generation_current(generation) {
        return Ok(false);
    }
    if has_close_btn && ax_lookup::press_close_button(&ax_el) {
        std::thread::sleep(Duration::from_millis(80));
        return Ok(true);
    }

    if !is_close_generation_current(generation) {
        return Ok(false);
    }
    ax_lookup::activate_process(info.owner_pid, window_id);
    ax_lookup::raise(&ax_el);
    std::thread::sleep(Duration::from_millis(60));
    if !is_close_generation_current(generation) {
        return Ok(false);
    }
    if ax_lookup::focused_window_id(info.owner_pid) == Some(window_id)
        && post_key_combo(K_VK_W, K_CG_EVENT_FLAG_MASK_COMMAND)
    {
        std::thread::sleep(Duration::from_millis(120));
        return Ok(!ax_lookup::is_window_on_screen(window_id));
    }
    Ok(false)
}

fn move_single_window_to_rect(
    pid: i32,
    wid: u32,
    current_frame: AxRect,
    target_display: AxRect,
    cascade_idx: usize,
    allow_unhide_unminimize: bool,
) -> bool {
    if allow_unhide_unminimize && ax_lookup::is_app_hidden(pid) {
        let _ = ax_lookup::set_app_hidden(pid, false);
        std::thread::sleep(Duration::from_millis(20));
    }
    let Some(ax_el) = ax_lookup::find(pid, wid, Some(current_frame)) else {
        return false;
    };
    if allow_unhide_unminimize && ax_lookup::is_minimized(&ax_el) {
        let _ = ax_lookup::unminimize(&ax_el);
        std::thread::sleep(Duration::from_millis(20));
    }
    let (resized, (tx, ty)) = plan_rescue_placement(current_frame, target_display, cascade_idx);
    if let Some((rw, rh)) = resized {
        let _ = ax_lookup::set_size(&ax_el, rw, rh);
    }
    if !ax_lookup::set_position(&ax_el, tx, ty) {
        return false;
    }
    std::thread::sleep(Duration::from_millis(30));
    let updated = ax_lookup::frame(&ax_el)
        .or_else(|| ax_lookup::cg_bounds(wid))
        .unwrap_or(current_frame);
    is_window_on_display(updated, target_display)
}

/// 将指定应用窗口迁移到目标虚拟显示器（严守「仅主窗迁入成功才迁子窗」铁律，并同步写入原子恢复日志）。
pub fn move_app_windows_to_virtual_display(app_id: &str, display_id: u32) -> Result<usize, String> {
    if !ax_lookup::ax_is_process_trusted() {
        return Err("缺少辅助功能权限，无法迁移窗口到虚拟显示器".to_string());
    }
    let target_disp = rc_capture_macos::list_online_displays()
        .into_iter()
        .find(|d| d.id == display_id)
        .map(|d| {
            AxRect::new(
                d.origin_x,
                d.origin_y,
                f64::from(d.width),
                f64::from(d.height),
            )
        })
        .ok_or_else(|| format!("未找到目标虚拟显示器 display_id={display_id}"))?;

    let mut shared = HashSet::new();
    shared.insert(app_id.to_string());
    let pid_map = catalog::resolve_shared_pid_to_bundle_map(&shared);
    if pid_map.is_empty() {
        return Ok(0);
    }

    let cg_wins: Vec<_> = ax_lookup::list_cg_windows(true)
        .into_iter()
        .filter(|w| {
            pid_map.contains_key(&w.owner_pid)
                && w.alpha > 0.01
                && (0..=25).contains(&w.layer)
                && w.bounds.width >= 140.0
                && w.bounds.height >= 120.0
        })
        .collect();
    if cg_wins.is_empty() {
        return Ok(0);
    }

    let Some(primary_wid) = cg_wins
        .iter()
        .max_by(|a, b| {
            a.bounds
                .area()
                .partial_cmp(&b.bounds.area())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|w| w.window_id)
    else {
        return Ok(0);
    };
    let child_ids: Vec<u32> = cg_wins
        .iter()
        .filter(|w| w.window_id != primary_wid)
        .map(|w| w.window_id)
        .collect();

    let by_id: HashMap<u32, (i32, AxRect)> = cg_wins
        .into_iter()
        .map(|w| (w.window_id, (w.owner_pid, w.bounds)))
        .collect();

    let mut cascade = 0usize;
    let mut newly_migrated = Vec::new();
    let moved = migrate_app_windows_with_primary_guard(primary_wid, &child_ids, |wid| {
        let Some(&(pid, bounds)) = by_id.get(&wid) else {
            return false;
        };
        if is_window_on_display(bounds, target_disp) {
            newly_migrated.push((wid, pid));
            return true;
        }
        let ok = move_single_window_to_rect(pid, wid, bounds, target_disp, cascade, false);
        if ok {
            cascade += 1;
            newly_migrated.push((wid, pid));
        }
        ok
    });

    if !newly_migrated.is_empty() {
        let mut lock = migrated_lock().lock().unwrap_or_else(|e| e.into_inner());
        for (wid, pid) in newly_migrated {
            lock.insert(
                wid,
                MigratedWindowRecord {
                    window_id: wid,
                    app_id: app_id.to_string(),
                    pid,
                    virtual_display_id: display_id,
                },
            );
        }
        persist_migrated_journal(&lock);
    }
    if moved > 0 {
        invalidate_all_sck_window_caches();
    }
    Ok(moved)
}

fn rescue_targets_with_verification(
    targets: Vec<(u32, i32, AxRect)>,
    physical: &[AxRect],
    main_rect: AxRect,
    live_cg_ids: &HashSet<u32>,
) -> usize {
    let mut outcomes: HashMap<u32, RescueOutcome> = HashMap::with_capacity(targets.len());
    let mut cascade = 0usize;
    let mut rescued = 0usize;

    for (wid, pid, bounds) in targets {
        if !live_cg_ids.contains(&wid) && ax_lookup::cg_window_info_single(wid).is_none() {
            outcomes.insert(wid, RescueOutcome::WindowGone);
            continue;
        }
        if physical.iter().any(|pd| is_window_on_display(bounds, *pd)) {
            outcomes.insert(wid, RescueOutcome::Rescued);
            continue;
        }
        if move_single_window_to_rect(pid, wid, bounds, main_rect, cascade, true) {
            cascade += 1;
            rescued += 1;
            outcomes.insert(wid, RescueOutcome::Rescued);
        } else {
            outcomes.insert(wid, RescueOutcome::Failed);
        }
    }

    let mut lock = migrated_lock().lock().unwrap_or_else(|e| e.into_inner());
    // 先清理已关闭的僵尸窗口 ID，再严格按验证结果仅移除 Rescued/WindowGone，保留 Failed 条目供重试。
    lock.retain(|wid, _| live_cg_ids.contains(wid));
    for (wid, outcome) in outcomes {
        if matches!(outcome, RescueOutcome::Rescued | RescueOutcome::WindowGone) {
            lock.remove(&wid);
        }
    }
    persist_migrated_journal(&lock);
    rescued
}

/// 将指定应用位于虚拟屏或已登记迁移的窗口救回主物理显示器安全区（验证成功才移出迁移表）。
pub fn rescue_app_windows_to_main(app_id: &str) -> Result<usize, String> {
    let (physical, virtuals, main_rect) = online_display_rects();
    let cg_all = ax_lookup::list_cg_windows(false);
    let live_by_wid: HashMap<u32, (i32, AxRect)> = cg_all
        .iter()
        .map(|w| (w.window_id, (w.owner_pid, w.bounds)))
        .collect();
    let live_ids: HashSet<u32> = live_by_wid.keys().copied().collect();

    let mut targets: Vec<(u32, i32, AxRect)> = Vec::new();
    let mut seen = HashSet::new();

    {
        let lock = migrated_lock().lock().unwrap_or_else(|e| e.into_inner());
        for (&wid, rec) in lock.iter() {
            if rec.app_id != app_id {
                continue;
            }
            if let Some(&(pid, bounds)) = live_by_wid.get(&wid) {
                if seen.insert(wid) {
                    targets.push((wid, pid, bounds));
                }
            }
        }
    }

    if !virtuals.is_empty() {
        let mut shared = HashSet::new();
        shared.insert(app_id.to_string());
        let pid_map = catalog::resolve_shared_pid_to_bundle_map(&shared);
        for w in &cg_all {
            if !pid_map.contains_key(&w.owner_pid) || seen.contains(&w.window_id) {
                continue;
            }
            let on_virtual = virtuals
                .values()
                .any(|vd| is_window_on_display(w.bounds, *vd));
            let on_physical = physical
                .iter()
                .any(|pd| is_window_on_display(w.bounds, *pd));
            if on_virtual && !on_physical && seen.insert(w.window_id) {
                targets.push((w.window_id, w.owner_pid, w.bounds));
            }
        }
    }

    let rescued = rescue_targets_with_verification(targets, &physical, main_rect, &live_ids);
    if rescued > 0 {
        invalidate_all_sck_window_caches();
    }
    Ok(rescued)
}

/// 仅将位于指定虚拟显示器 `display_id`（或已登记至该虚拟屏）的窗口救回主物理显示器安全区，
/// 严禁误伤并发全屏虚拟显示器上的其他窗口（Host P1-6）。
pub fn rescue_windows_from_virtual_display(display_id: u32) -> Result<usize, String> {
    let _ = bump_close_queue_generation();
    let (physical, virtuals, main_rect) = online_display_rects();
    let cg_all = ax_lookup::list_cg_windows(false);
    let live_by_wid: HashMap<u32, (i32, AxRect)> = cg_all
        .iter()
        .map(|w| (w.window_id, (w.owner_pid, w.bounds)))
        .collect();
    let live_ids: HashSet<u32> = live_by_wid.keys().copied().collect();

    let mut targets: Vec<(u32, i32, AxRect)> = Vec::new();
    let mut seen = HashSet::new();

    {
        let lock = migrated_lock().lock().unwrap_or_else(|e| e.into_inner());
        for (&wid, rec) in lock.iter() {
            if rec.virtual_display_id != display_id && rec.virtual_display_id != 0 {
                continue;
            }
            if let Some(&(pid, bounds)) = live_by_wid.get(&wid) {
                if seen.insert(wid) {
                    targets.push((wid, pid, bounds));
                }
            }
        }
    }

    if let Some(&target_vd_rect) = virtuals.get(&display_id) {
        let my_pid = std::process::id() as i32;
        for w in &cg_all {
            if w.owner_pid <= 1
                || w.owner_pid == my_pid
                || !(0..=25).contains(&w.layer)
                || seen.contains(&w.window_id)
            {
                continue;
            }
            let on_target_vd = is_window_on_display(w.bounds, target_vd_rect);
            let on_physical = physical
                .iter()
                .any(|pd| is_window_on_display(w.bounds, *pd));
            if on_target_vd && !on_physical && seen.insert(w.window_id) {
                targets.push((w.window_id, w.owner_pid, w.bounds));
            }
        }
    }

    let rescued = rescue_targets_with_verification(targets, &physical, main_rect, &live_ids);
    if rescued > 0 {
        invalidate_all_sck_window_caches();
    }
    Ok(rescued)
}

/// 无条件将全部已迁入虚拟屏或落于虚拟屏的窗口救回主物理显示器安全区（退场清理前必调，验证成功才移除）。
pub fn rescue_all_windows_to_main() -> Result<usize, String> {
    let _ = bump_close_queue_generation();
    let (physical, virtuals, main_rect) = online_display_rects();
    let cg_all = ax_lookup::list_cg_windows(false);
    let live_by_wid: HashMap<u32, (i32, AxRect)> = cg_all
        .iter()
        .map(|w| (w.window_id, (w.owner_pid, w.bounds)))
        .collect();
    let live_ids: HashSet<u32> = live_by_wid.keys().copied().collect();

    let mut targets: Vec<(u32, i32, AxRect)> = Vec::new();
    let mut seen = HashSet::new();

    {
        let lock = migrated_lock().lock().unwrap_or_else(|e| e.into_inner());
        for &wid in lock.keys() {
            if let Some(&(pid, bounds)) = live_by_wid.get(&wid) {
                if seen.insert(wid) {
                    targets.push((wid, pid, bounds));
                }
            }
        }
    }

    if !virtuals.is_empty() {
        let my_pid = std::process::id() as i32;
        for w in &cg_all {
            if w.owner_pid <= 1
                || w.owner_pid == my_pid
                || !(0..=25).contains(&w.layer)
                || seen.contains(&w.window_id)
            {
                continue;
            }
            let on_virtual = virtuals
                .values()
                .any(|vd| is_window_on_display(w.bounds, *vd));
            let on_physical = physical
                .iter()
                .any(|pd| is_window_on_display(w.bounds, *pd));
            if on_virtual && !on_physical && seen.insert(w.window_id) {
                targets.push((w.window_id, w.owner_pid, w.bounds));
            }
        }
    }

    let rescued = rescue_targets_with_verification(targets, &physical, main_rect, &live_ids);
    if rescued > 0 {
        invalidate_all_sck_window_caches();
    }
    Ok(rescued)
}

/// 进程启动时读取原子崩溃恢复日志，将上次异常退出滞留在屏外/虚拟屏的窗口救回主物理显示器安全区（Host P1-6）。
pub fn recover_window_mode_on_startup() -> usize {
    let journal_path = default_rescue_journal_path();
    let records = read_rescue_journal(&journal_path);
    if records.is_empty() {
        return 0;
    }
    if !ax_lookup::ax_is_process_trusted() {
        return 0;
    }
    {
        let mut lock = migrated_lock().lock().unwrap_or_else(|e| e.into_inner());
        for rec in records {
            lock.insert(rec.window_id, rec);
        }
    }
    rescue_all_windows_to_main().unwrap_or(0)
}

/// 将单个屏外窗口自动救回锚点物理屏安全区（供拓扑巡检调用）。
pub(crate) fn rescue_offscreen_window_to_physical(
    pid: i32,
    wid: u32,
    frame: AxRect,
    anchor_display: AxRect,
    cascade_idx: usize,
) -> bool {
    let ok = move_single_window_to_rect(pid, wid, frame, anchor_display, cascade_idx, false);
    if ok {
        invalidate_all_sck_window_caches();
    }
    ok
}
