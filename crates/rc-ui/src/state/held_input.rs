//! 单次会话高频键鼠按压追踪器与输入快路径目标句柄（`HeldInputTracker` + `ActiveInputTarget`）。
//!
//! 负责将 DOM 键鼠输入（`UiInputEvent`）与 macOS `SystemShortcutTap` 原生 Set-1 扫描码纳入同一
//! 会话级叶锁账本 `ActiveInputTarget::held`，与 `release_all_held()` 严格线性化，杜绝跨线程 TOCTOU
//! 与失焦/切只读/锁屏/断开漏放。

#![deny(unsafe_code)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use rc_ui::input_bridge::UiInputEvent;
use rc_ui::session_bridge::{SessionHandle, SessionInputHandle};

use super::{unpack_video_size, ActiveSession};

/// 单次会话已转发但尚未释放的 DOM 与原生快捷键键鼠按压状态追踪器（仅键/按钮事件触碰，移动/滚轮零开销）。
#[derive(Debug, Default)]
pub struct HeldInputTracker {
    pressed_keys: Vec<String>,
    pressed_native_keys: Vec<u16>,
    pressed_buttons_mask: u8,
}

fn is_modifier_dom_code(code: &str) -> bool {
    matches!(
        code,
        "ControlLeft"
            | "ControlRight"
            | "ShiftLeft"
            | "ShiftRight"
            | "AltLeft"
            | "AltRight"
            | "MetaLeft"
            | "MetaRight"
    )
}

fn modifier_flags_from_codes(codes: &[String]) -> (bool, bool, bool, bool) {
    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut meta = false;
    for c in codes {
        match c.as_str() {
            "ControlLeft" | "ControlRight" => ctrl = true,
            "ShiftLeft" | "ShiftRight" => shift = true,
            "AltLeft" | "AltRight" => alt = true,
            "MetaLeft" | "MetaRight" => meta = true,
            _ => {}
        }
    }
    (ctrl, shift, alt, meta)
}

fn native_modifier_bit_for_scancode(scancode: u16) -> Option<u8> {
    use rc_input::batch::modifier_bits;
    match scancode {
        0x001D => Some(modifier_bits::LEFT_CTRL),
        0xE01D => Some(modifier_bits::RIGHT_CTRL),
        0x002A => Some(modifier_bits::LEFT_SHIFT),
        0x0036 => Some(modifier_bits::RIGHT_SHIFT),
        0x0038 => Some(modifier_bits::LEFT_ALT),
        0xE038 => Some(modifier_bits::RIGHT_ALT),
        0xE05B => Some(modifier_bits::LEFT_GUI),
        0xE05C => Some(modifier_bits::RIGHT_GUI),
        _ => None,
    }
}

fn native_modifier_bits_from_scancodes(scancodes: &[u16]) -> u8 {
    let mut bits = 0u8;
    for &sc in scancodes {
        if let Some(bit) = native_modifier_bit_for_scancode(sc) {
            bits |= bit;
        }
    }
    bits
}

impl HeldInputTracker {
    /// 上限防极端异常注入无界增长（物理键盘并发按压远小于 32 键）。
    const MAX_TRACKED_KEYS: usize = 32;

    /// 查询指定 DOM `KeyboardEvent.code` 当前是否已处于按下态（用于区分首次按下与系统按键连发）。
    #[inline]
    pub fn is_key_pressed(&self, code: &str) -> bool {
        self.pressed_keys.iter().any(|k| k == code)
    }

    /// 记录 DOM 键/鼠标按钮按下或抬起状态（排除锁存键 `CapsLock` 及空键码）。
    pub fn record_ui_input(&mut self, ev: &UiInputEvent) {
        match ev {
            UiInputEvent::Key { code, pressed, .. } => {
                if code.is_empty() || code == "CapsLock" {
                    return;
                }
                if *pressed {
                    if !self.pressed_keys.iter().any(|k| k == code)
                        && self.pressed_keys.len() < Self::MAX_TRACKED_KEYS
                    {
                        self.pressed_keys.push(code.clone());
                    }
                } else {
                    self.pressed_keys.retain(|k| k != code);
                }
            }
            UiInputEvent::MouseButton { button, pressed } => {
                if *button <= 4 {
                    let bit = 1u8 << *button;
                    if *pressed {
                        self.pressed_buttons_mask |= bit;
                    } else {
                        self.pressed_buttons_mask &= !bit;
                    }
                }
            }
            UiInputEvent::MouseMove { .. } | UiInputEvent::MouseWheel { .. } => {}
        }
    }

    /// 记录通过 macOS `SystemShortcutTap` 直投的原生 Set-1 扫描码按压态（排除 `CapsLock`）。
    pub fn record_native_key(&mut self, scancode: u16, pressed: bool) {
        if scancode == 0 || scancode == rc_input::KEY_SCANCODE_CAPS_LOCK {
            return;
        }
        if pressed {
            if !self.pressed_native_keys.contains(&scancode)
                && self.pressed_native_keys.len() < Self::MAX_TRACKED_KEYS
            {
                self.pressed_native_keys.push(scancode);
            }
        } else {
            self.pressed_native_keys.retain(|&sc| sc != scancode);
        }
    }

    /// 排空全部仍处于按下态的 DOM 鼠标键与键盘键（先鼠标/普通键、后修饰键，逐位递减修饰快照）。
    pub fn drain_release_events(&mut self) -> Vec<UiInputEvent> {
        let mut out = Vec::new();
        let mask = self.pressed_buttons_mask;
        self.pressed_buttons_mask = 0;
        if mask != 0 {
            for btn in 0u8..=4 {
                if (mask & (1u8 << btn)) != 0 {
                    out.push(UiInputEvent::MouseButton {
                        button: btn,
                        pressed: false,
                    });
                }
            }
        }
        if self.pressed_keys.is_empty() {
            return out;
        }
        let keys = std::mem::take(&mut self.pressed_keys);
        let mut normal = Vec::new();
        let mut mods = Vec::new();
        for code in keys {
            if is_modifier_dom_code(&code) {
                mods.push(code);
            } else {
                normal.push(code);
            }
        }
        let (ctrl, shift, alt, meta) = modifier_flags_from_codes(&mods);
        for code in normal {
            out.push(UiInputEvent::Key {
                code,
                pressed: false,
                ctrl,
                shift,
                alt,
                meta,
            });
        }
        while let Some(code) = mods.pop() {
            let (ctrl, shift, alt, meta) = modifier_flags_from_codes(&mods);
            out.push(UiInputEvent::Key {
                code,
                pressed: false,
                ctrl,
                shift,
                alt,
                meta,
            });
        }
        out
    }

    /// 排空全部仍处于按下态的原生快捷键扫描码（先普通键逆序、后修饰键逆序，逐位递减 8 位修饰快照）。
    pub fn drain_release_native_events(&mut self) -> Vec<rc_input::InputEvent> {
        if self.pressed_native_keys.is_empty() {
            return Vec::new();
        }
        let keys = std::mem::take(&mut self.pressed_native_keys);
        let mut normal = Vec::new();
        let mut mods = Vec::new();
        for sc in keys {
            if native_modifier_bit_for_scancode(sc).is_some() {
                mods.push(sc);
            } else {
                normal.push(sc);
            }
        }
        let mut out = Vec::with_capacity(normal.len() + mods.len());
        let active_mods = native_modifier_bits_from_scancodes(&mods);
        for sc in normal.into_iter().rev() {
            out.push(rc_input::InputEvent::Key {
                scancode: sc,
                pressed: false,
                modifiers: active_mods,
            });
        }
        while let Some(sc) = mods.pop() {
            let remaining = native_modifier_bits_from_scancodes(&mods);
            out.push(rc_input::InputEvent::Key {
                scancode: sc,
                pressed: false,
                modifiers: remaining,
            });
        }
        out
    }
}

/// 独立于 `SessionEntry::state` 的高频键鼠输入快路径目标句柄（供 `send_input_event` 与单应用代理输入无锁/低锁直达队列）。
#[derive(Clone)]
pub struct ActiveInputTarget {
    /// 对应活动会话槽位 ID `ActiveSession::id`。
    pub sid: u64,
    /// 对应本次 `SessionHandle::spawn` 代际号 `ActiveSession::handle_gen`（防重连 ABA）。
    pub handle_gen: u64,
    /// 轻量可克隆会话输入句柄（内部直接推入 `BoundedInputQueue` 并按需唤醒发送传输）。
    pub input: SessionInputHandle,
    /// 指向活动 `SessionHandle` 的弱引用（用于单应用窗口键鼠/IME 快路径直投，绕开 `AppState::session` 粗锁，PERF-P2-3）。
    pub window_session: Weak<SessionHandle>,
    /// 无锁打包的远端视频分辨率 `(width << 32) | height`。
    pub video_size_packed: Arc<AtomicU64>,
    /// 镜像观看模式标志（供快捷键 tap 与按压追踪无锁判定，脱离 `AppState::session` 粗锁）。
    pub watch_only: Arc<AtomicBool>,
    /// 当前会话仍处于按下态的 DOM + 原生键鼠集合（仅在 Key/MouseButton 时短持叶锁串行更新与释放）。
    pub held: Arc<Mutex<HeldInputTracker>>,
}

impl ActiveInputTarget {
    /// 读取最新远端视频分辨率。
    #[inline]
    pub fn video_size(&self) -> Option<(u32, u32)> {
        unpack_video_size(self.video_size_packed.load(Ordering::Acquire))
    }

    /// 同步更新镜像观看模式标志。
    #[inline]
    pub fn set_watch_only(&self, enabled: bool) {
        self.watch_only.store(enabled, Ordering::Release);
    }

    /// 判断本输入目标当前是否处于可写入控制状态（非观看模式且会话仍在运行）。
    #[inline]
    pub fn is_controllable(&self) -> bool {
        !self.watch_only.load(Ordering::Acquire) && self.input.is_running()
    }

    /// 发送一条 DOM / UI 输入事件，并对 Key / MouseButton 在同一叶锁 `self.held` 内原子完成
    /// 「入队 + 记账」，彻底消除与 `release_all_held()` 之间的跨线程 TOCTOU 漏放窗口；
    /// `MouseMove` / `MouseWheel` 保持零锁热路径直返。
    ///
    /// 返回 `true` 表示遇到未映射的 DOM `KeyboardEvent.code`。
    #[inline]
    pub fn send_ui_input_tracked(&self, ev: &UiInputEvent) -> bool {
        self.send_ui_input_tracked_inner(ev, || self.input.sync_clipboard_now())
    }

    #[cfg(test)]
    pub(crate) fn send_ui_input_tracked_with_paste_hook(
        &self,
        ev: &UiInputEvent,
        on_paste_sync: impl FnOnce(),
    ) -> bool {
        self.send_ui_input_tracked_inner(ev, on_paste_sync)
    }

    #[inline]
    fn send_ui_input_tracked_inner(&self, ev: &UiInputEvent, on_paste_sync: impl FnOnce()) -> bool {
        if matches!(
            ev,
            UiInputEvent::MouseMove { .. } | UiInputEvent::MouseWheel { .. }
        ) {
            return self.input.send_ui_input(ev, self.video_size());
        }
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if let UiInputEvent::Key {
            code,
            pressed: true,
            ctrl,
            meta,
            ..
        } = ev
        {
            if code == "KeyV"
                && (*meta || *ctrl)
                && self.is_controllable()
                && !held.is_key_pressed("KeyV")
            {
                on_paste_sync();
            }
        }
        let unmapped = self.input.send_ui_input(ev, self.video_size());
        if !unmapped && self.is_controllable() {
            held.record_ui_input(ev);
        }
        unmapped
    }

    /// 在仍允许发送输入时于 `self.held` 叶锁内原子排空全部按住的 DOM 与原生快捷键键鼠并补发配对抬起事件
    /// （与 `send_ui_input_tracked` / `send_native_key` 严格线性化，杜绝先松后按与漏放）。
    pub fn release_all_held(&self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let ui_events = held.drain_release_events();
        let native_events = held.drain_release_native_events();
        if ui_events.is_empty() && native_events.is_empty() {
            return;
        }
        let video_size = self.video_size();
        for ev in &ui_events {
            let _ = self.input.send_ui_input(ev, video_size);
        }
        for ev in native_events {
            self.input.send_input(ev);
        }
    }

    /// 低锁直投原生按键扫描码并同步记账至 `self.held`（供 macOS `SystemShortcutTap` 回调使用，绝不触碰粗锁）。
    #[inline]
    pub fn send_native_key(&self, scancode: u16, pressed: bool, modifiers: u8) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_controllable() {
            return;
        }
        self.input.send_input(rc_input::InputEvent::Key {
            scancode,
            pressed,
            modifiers,
        });
        held.record_native_key(scancode, pressed);
    }

    /// 低锁直投单应用窗口键鼠输入事件（绕开 `AppState::session` 粗锁，PERF-P2-3）。
    #[inline]
    pub fn send_window_input(&self, window_id: u32, ev: rc_input::InputEvent) {
        if window_id == 0 || self.watch_only.load(Ordering::Acquire) || !self.input.is_running() {
            return;
        }
        if let Some(session) = self.window_session.upgrade() {
            session.send_window_input_fast(window_id, ev);
        }
    }

    /// 低锁直投单应用窗口本地 IME Unicode 文本（绕开 `AppState::session` 粗锁）。
    #[inline]
    pub fn send_window_unicode_text(&self, window_id: u32, text: String) {
        if self.watch_only.load(Ordering::Acquire) || !self.input.is_running() || text.is_empty() {
            return;
        }
        if let Some(session) = self.window_session.upgrade() {
            session.send_window_unicode_text(window_id, text);
        }
    }
}

impl ActiveSession<Arc<SessionHandle>> {
    /// 提取用于高频键鼠输入的轻量目标句柄（脱离 `AppState::session` 锁）。
    pub fn input_target(&self) -> ActiveInputTarget {
        ActiveInputTarget {
            sid: self.id,
            handle_gen: self.handle_gen,
            input: self.handle.input_handle(),
            window_session: Arc::downgrade(&self.handle),
            video_size_packed: Arc::clone(&self.video_size_packed),
            watch_only: Arc::new(AtomicBool::new(self.watch_only)),
            held: Arc::new(Mutex::new(HeldInputTracker::default())),
        }
    }
}
