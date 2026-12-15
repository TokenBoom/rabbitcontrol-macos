//! macOS 系统快捷键主动拦截器（Active `CGEventTap`）。
//!
//! 当控制端 S1 远控窗口处于前台焦点且「发送系统快捷键到被控端」开关打开时，
//! 拦截 macOS 系统级快捷键（如 `Cmd+Tab`、`Cmd+Space`、`Cmd+W`、`Cmd+H`、`Cmd+M`、`Cmd+Q`、
//! `Cmd+Shift+3/4/5`、`Ctrl+Arrow` 等），避开用户配置的例外列表，
//! 在本地吞掉事件并立即通过回调定向转发给该按键归属会话的被控端。
//!
//! # 安全与稳定性约束
//! - 全部拦截状态（`enabled`、`focused_sid`、`suspended_sid`、`owner_sid`、被吞键集合、
//!   8 槽位左右合成修饰键与例外列表）统一由单一叶锁 `Mutex<TapState>` 串行保护，并在持锁期间
//!   顺序触发非阻塞 `on_event`（调用方严禁在 `on_event` 内反向调用 `SystemShortcutTap`
//!   或获取粗锁），彻底消除跨线程 TOCTOU、乱序释放与修饰位写复活；
//! - 每次按下事件都记录权威 `owner_sid`，失焦、切会话、只读、锁屏或超时恢复时的补发抬起事件
//!   均显式携带 `target_sid = owner_sid`，绝不依赖易变的全局焦点态，杜绝多会话串台或丢释放；
//! - 遇到 `kCGEventTapDisabledByTimeout` / `kCGEventTapDisabledByUserInput` 立即恢复启用并释放残留态；
//! - 未授辅助功能/输入监控权限时优雅返回 `Err`，不影响常规 WebView 键盘输入。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use core_foundation::base::TCFType;
use core_foundation::mach_port::{CFMachPort, CFMachPortRef};
use core_foundation::runloop::CFRunLoop;
use core_foundation_sys::mach_port::CFMachPortInvalidate;
use core_foundation_sys::runloop::{
    kCFRunLoopCommonModes, kCFRunLoopDefaultMode, CFRunLoopSourceInvalidate,
};
use core_graphics::event::{CGEventFlags, CGEventType, EventField};
use rc_input::batch::modifier_bits;

use super::{
    NX_DEVICELALTKEYMASK, NX_DEVICELCMDKEYMASK, NX_DEVICELCTLKEYMASK, NX_DEVICELSHIFTKEYMASK,
    NX_DEVICERALTKEYMASK, NX_DEVICERCMDKEYMASK, NX_DEVICERCTLKEYMASK, NX_DEVICERSHIFTKEYMASK,
};
use crate::keymap::Key;
use crate::scancode::set1_scancode;

type CGEventRef = *mut c_void;
type CGEventTapProxy = *mut c_void;
type CGEventMask = u64;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

/// 8 槽位左右修饰键表（位定义逐位对齐 `rc_input::batch::modifier_bits` 与 Set-1 扫描码）。
const MOD_SCANCODE_TABLE: [(u8, u16); 8] = [
    (modifier_bits::LEFT_CTRL, 0x001D),
    (modifier_bits::RIGHT_CTRL, 0xE01D),
    (modifier_bits::LEFT_ALT, 0x0038),
    (modifier_bits::RIGHT_ALT, 0xE038),
    (modifier_bits::LEFT_SHIFT, 0x002A),
    (modifier_bits::RIGHT_SHIFT, 0x0036),
    (modifier_bits::LEFT_GUI, 0xE05B),
    (modifier_bits::RIGHT_GUI, 0xE05C),
];

type RawTapCallback = unsafe extern "C" fn(
    proxy: CGEventTapProxy,
    ty: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: CGEventMask,
        callback: RawTapCallback,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: u8);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
}

/// 被拦截的系统快捷键转发载荷（纯值，供上层直发 `rc_input::InputEvent::Key`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterceptedShortcutEvent {
    /// 权威归属会话 ID（按下与配对释放始终绑定同一会话，绝不串台或因失焦归零丢失）。
    pub target_sid: u64,
    /// 目标主键或修饰键的 Set-1 扫描码。
    pub scancode: u16,
    /// `true` = 按下，`false` = 抬起。
    pub pressed: bool,
    /// 8 位左右修饰键快照位（严格对齐 `rc_input::batch::modifier_bits`）。
    pub modifiers: u8,
    /// 是否按下 Cmd（左或右 Meta）。
    pub meta: bool,
    /// 是否按下 Ctrl（左或右）。
    pub ctrl: bool,
    /// 是否按下 Alt/Option（左或右）。
    pub alt: bool,
    /// 是否按下 Shift（左或右）。
    pub shift: bool,
}

/// 将 macOS 虚拟键码映射为逻辑 [`Key`] 与规范短名称（用于匹配例外快捷键列表）。
pub(crate) fn mac_vk_to_key_and_name(vk: u16) -> Option<(Key, &'static str)> {
    match vk {
        0x30 => Some((Key::Tab, "tab")),
        0x31 => Some((Key::Space, "space")),
        0x35 => Some((Key::Escape, "esc")),
        0x32 => Some((Key::Grave, "`")),
        0x0C => Some((Key::Q, "q")),
        0x0D => Some((Key::W, "w")),
        0x04 => Some((Key::H, "h")),
        0x2E => Some((Key::M, "m")),
        0x14 => Some((Key::Digit3, "3")),
        0x15 => Some((Key::Digit4, "4")),
        0x17 => Some((Key::Digit5, "5")),
        0x7B => Some((Key::ArrowLeft, "left")),
        0x7C => Some((Key::ArrowRight, "right")),
        0x7D => Some((Key::ArrowDown, "down")),
        0x7E => Some((Key::ArrowUp, "up")),
        _ => None,
    }
}

/// 判断该按键 + 修饰键组合是否属于需要主动拦截的 macOS 系统快捷键，返回规范化组合键标识（如 `"cmd+tab"`）。
pub(crate) fn classify_system_shortcut(vk: u16, flags: u64) -> Option<(Key, String)> {
    let f = CGEventFlags::from_bits_truncate(flags);
    let cmd = f.contains(CGEventFlags::CGEventFlagCommand);
    let ctrl = f.contains(CGEventFlags::CGEventFlagControl);
    let alt = f.contains(CGEventFlags::CGEventFlagAlternate);
    let shift = f.contains(CGEventFlags::CGEventFlagShift);

    let (key, name) = mac_vk_to_key_and_name(vk)?;
    let is_sys = match (cmd, ctrl, alt, shift, name) {
        // Cmd+Tab / Cmd+Shift+Tab / Cmd+Space / Cmd+` / Cmd+W / Cmd+H / Cmd+Opt+H / Cmd+M / Cmd+Q / Cmd+Opt+Esc
        (true, false, false, _, "tab") => true,
        (true, false, false, false, "space") => true,
        (true, false, false, _, "`") => true,
        (true, false, false, false, "w") => true,
        (true, false, _, false, "h") => true,
        (true, false, false, false, "m") => true,
        (true, false, false, false, "q") => true,
        (true, false, true, false, "esc") => true,
        (true, false, false, true, "3" | "4" | "5") => true,
        // Mission Control / Spaces：Ctrl+Up / Down / Left / Right
        (false, true, false, false, "up" | "down" | "left" | "right") => true,
        _ => false,
    };
    if !is_sys {
        return None;
    }

    let mut parts: Vec<&str> = Vec::with_capacity(4);
    if ctrl {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    if cmd {
        parts.push("cmd");
    }
    parts.push(name);
    Some((key, parts.join("+")))
}

/// 判断规范化后的组合键是否命中例外列表（支持反向/变体继承：如勾选 `cmd+tab` 同时放行 `shift+cmd+tab`）。
pub(crate) fn is_shortcut_excepted(exceptions: &HashSet<String>, combo_id: &str) -> bool {
    if exceptions.contains(combo_id) {
        return true;
    }
    match combo_id {
        "shift+cmd+tab" => exceptions.contains("cmd+tab"),
        "alt+cmd+h" => exceptions.contains("cmd+h"),
        "shift+cmd+`" => exceptions.contains("cmd+`"),
        _ => false,
    }
}

/// 将用户输入的例外快捷键字符串规范化为小写（如 `"⌘Tab"` / `"Cmd+Tab"` → `"cmd+tab"`）。
pub fn normalize_shortcut_id(raw: &str) -> String {
    let s = raw
        .trim()
        .to_ascii_lowercase()
        .replace('⌘', "cmd+")
        .replace('⌃', "ctrl+")
        .replace('⌥', "alt+")
        .replace('⇧', "shift+")
        .replace("command", "cmd")
        .replace("meta", "cmd")
        .replace("option", "alt")
        .replace("control", "ctrl")
        .replace("escape", "esc");
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut cmd = false;
    let mut main_key = String::new();
    for tok in s.split('+').map(str::trim).filter(|t| !t.is_empty()) {
        match tok {
            "ctrl" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "cmd" => cmd = true,
            other => main_key = other.to_string(),
        }
    }
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    if ctrl {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    if cmd {
        parts.push("cmd");
    }
    if !main_key.is_empty() {
        parts.push(&main_key);
    }
    parts.join("+")
}

struct TapState {
    enabled: bool,
    /// 当前获焦且可控的 S1 会话 ID（0 表示当前无获焦可控会话）。
    focused_sid: u64,
    /// 当前因弹窗/菜单/输入框而暂停系统快捷键拦截的会话 ID（0 表示未暂停）。
    suspended_sid: u64,
    /// 当前持有 `active_swallowed_vks` / `synthetic_mods_held` 的权威归属会话 ID。
    owner_sid: u64,
    /// 通过快捷键拦截合成发送给 `owner_sid`、当前仍处于按下态的 8 位左右修饰键位掩码。
    synthetic_mods_held: u8,
    /// 记录被拦截按下但尚未抬起的按键（按压序保序去重，释放时确定性逆序抬起）。
    active_swallowed_vks: Vec<u16>,
    exceptions: HashSet<String>,
}

struct TapShared {
    stop: AtomicBool,
    tap_port: AtomicUsize,
    state: Mutex<TapState>,
    on_event: Arc<dyn Fn(InterceptedShortcutEvent) + Send + Sync>,
}

fn emit_key_event(
    on_event: &(dyn Fn(InterceptedShortcutEvent) + Send + Sync),
    target_sid: u64,
    scancode: u16,
    pressed: bool,
    modifiers: u8,
) {
    if target_sid == 0 {
        return;
    }
    on_event(InterceptedShortcutEvent {
        target_sid,
        scancode,
        pressed,
        modifiers,
        meta: (modifiers & (modifier_bits::LEFT_GUI | modifier_bits::RIGHT_GUI)) != 0,
        ctrl: (modifiers & (modifier_bits::LEFT_CTRL | modifier_bits::RIGHT_CTRL)) != 0,
        alt: (modifiers & (modifier_bits::LEFT_ALT | modifier_bits::RIGHT_ALT)) != 0,
        shift: (modifiers & (modifier_bits::LEFT_SHIFT | modifier_bits::RIGHT_SHIFT)) != 0,
    });
}

fn release_all_synthetic_locked(
    state: &mut TapState,
    on_event: &(dyn Fn(InterceptedShortcutEvent) + Send + Sync),
) {
    let owner_sid = state.owner_sid;
    let stale_vks = std::mem::take(&mut state.active_swallowed_vks);
    let held_mods = state.synthetic_mods_held;
    state.synthetic_mods_held = 0;
    state.owner_sid = 0;
    if owner_sid == 0 {
        return;
    }
    for vk in stale_vks.into_iter().rev() {
        if let Some((key, _)) = mac_vk_to_key_and_name(vk) {
            if let Some(scancode) = set1_scancode(key) {
                emit_key_event(on_event, owner_sid, scancode, false, held_mods);
            }
        }
    }
    if held_mods != 0 {
        let mut remaining = held_mods;
        for &(bit, sc) in MOD_SCANCODE_TABLE.iter().rev() {
            if (remaining & bit) != 0 {
                remaining &= !bit;
                emit_key_event(on_event, owner_sid, sc, false, remaining);
            }
        }
    }
}

/// 解析 `CGEventFlags` 的 8 位精确左右修饰键掩码（对齐 `rc_input::batch::modifier_bits`）。
///
/// 当事件携带真实硬件左右设备位（`NX_DEVICE*KEYMASK`）时精确区分左右键，避免按右 Command 误合成左 Command；
/// 仅在合成事件只置通用标志位未置设备位时安全回退至对应左侧位。
pub(crate) fn modifier_bits_from_flags(flags: u64) -> u8 {
    let f = CGEventFlags::from_bits_truncate(flags);
    let mut bits = 0u8;

    if f.contains(CGEventFlags::CGEventFlagControl) {
        let mut any = false;
        if (flags & NX_DEVICELCTLKEYMASK) != 0 {
            bits |= modifier_bits::LEFT_CTRL;
            any = true;
        }
        if (flags & NX_DEVICERCTLKEYMASK) != 0 {
            bits |= modifier_bits::RIGHT_CTRL;
            any = true;
        }
        if !any {
            bits |= modifier_bits::LEFT_CTRL;
        }
    }
    if f.contains(CGEventFlags::CGEventFlagShift) {
        let mut any = false;
        if (flags & NX_DEVICELSHIFTKEYMASK) != 0 {
            bits |= modifier_bits::LEFT_SHIFT;
            any = true;
        }
        if (flags & NX_DEVICERSHIFTKEYMASK) != 0 {
            bits |= modifier_bits::RIGHT_SHIFT;
            any = true;
        }
        if !any {
            bits |= modifier_bits::LEFT_SHIFT;
        }
    }
    if f.contains(CGEventFlags::CGEventFlagAlternate) {
        let mut any = false;
        if (flags & NX_DEVICELALTKEYMASK) != 0 {
            bits |= modifier_bits::LEFT_ALT;
            any = true;
        }
        if (flags & NX_DEVICERALTKEYMASK) != 0 {
            bits |= modifier_bits::RIGHT_ALT;
            any = true;
        }
        if !any {
            bits |= modifier_bits::LEFT_ALT;
        }
    }
    if f.contains(CGEventFlags::CGEventFlagCommand) {
        let mut any = false;
        if (flags & NX_DEVICELCMDKEYMASK) != 0 {
            bits |= modifier_bits::LEFT_GUI;
            any = true;
        }
        if (flags & NX_DEVICERCMDKEYMASK) != 0 {
            bits |= modifier_bits::RIGHT_GUI;
            any = true;
        }
        if !any {
            bits |= modifier_bits::LEFT_GUI;
        }
    }
    bits
}

/// 纯逻辑处理单条 `KeyDown` / `KeyUp` / `FlagsChanged` 事件（便于离线全路径并发与多会话测试）。
///
/// 返回 `true` 表示应吞掉该事件（回调返回 `NULL`），`false` 表示原样放行。
fn handle_tap_input_event(shared: &TapShared, ty: u32, vk: u16, flags: u64) -> bool {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());

    if ty == K_CG_EVENT_FLAGS_CHANGED {
        let held = state.synthetic_mods_held;
        if held != 0 && state.owner_sid != 0 {
            let cur_mods = modifier_bits_from_flags(flags);
            let released = held & !cur_mods;
            if released != 0 {
                let owner_sid = state.owner_sid;
                let mut remaining = held;
                state.synthetic_mods_held = held & cur_mods;
                if state.synthetic_mods_held == 0 && state.active_swallowed_vks.is_empty() {
                    state.owner_sid = 0;
                }
                for &(bit, sc) in MOD_SCANCODE_TABLE.iter().rev() {
                    if (released & bit) != 0 {
                        remaining &= !bit;
                        emit_key_event(shared.on_event.as_ref(), owner_sid, sc, false, remaining);
                    }
                }
            }
        }
        // `FlagsChanged` 本身始终放行给本机系统，绝不破坏本地修饰键状态。
        return false;
    }

    if ty == K_CG_EVENT_KEY_UP {
        if let Some(pos) = state.active_swallowed_vks.iter().position(|&k| k == vk) {
            state.active_swallowed_vks.remove(pos);
            let owner_sid = state.owner_sid;
            if state.active_swallowed_vks.is_empty() && state.synthetic_mods_held == 0 {
                state.owner_sid = 0;
            }
            if owner_sid != 0 {
                if let Some((key, _)) = mac_vk_to_key_and_name(vk) {
                    if let Some(scancode) = set1_scancode(key) {
                        let modifiers = modifier_bits_from_flags(flags);
                        emit_key_event(
                            shared.on_event.as_ref(),
                            owner_sid,
                            scancode,
                            false,
                            modifiers,
                        );
                    }
                }
            }
            return true;
        }
        return false;
    }

    if ty != K_CG_EVENT_KEY_DOWN {
        return false;
    }

    if !state.enabled || state.focused_sid == 0 || state.suspended_sid == state.focused_sid {
        return false;
    }

    let Some((key, combo_id)) = classify_system_shortcut(vk, flags) else {
        return false;
    };

    if is_shortcut_excepted(&state.exceptions, &combo_id) {
        return false;
    }

    let Some(scancode) = set1_scancode(key) else {
        return false;
    };

    let target_sid = state.focused_sid;
    if state.owner_sid != 0 && state.owner_sid != target_sid {
        release_all_synthetic_locked(&mut state, shared.on_event.as_ref());
    }
    state.owner_sid = target_sid;
    if !state.active_swallowed_vks.contains(&vk) {
        state.active_swallowed_vks.push(vk);
    }

    let modifiers = modifier_bits_from_flags(flags);
    let prev_held = state.synthetic_mods_held;
    let newly_pressed = modifiers & !prev_held;
    if newly_pressed != 0 {
        let mut cur_held = prev_held;
        state.synthetic_mods_held = prev_held | modifiers;
        for &(bit, sc) in &MOD_SCANCODE_TABLE {
            if (newly_pressed & bit) != 0 {
                cur_held |= bit;
                emit_key_event(shared.on_event.as_ref(), target_sid, sc, true, cur_held);
            }
        }
    }
    emit_key_event(
        shared.on_event.as_ref(),
        target_sid,
        scancode,
        true,
        modifiers,
    );
    true
}

unsafe extern "C" fn shortcut_tap_callback(
    _proxy: CGEventTapProxy,
    ty: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    // SAFETY: `user_info` 是 `run_shortcut_tap_loop` 栈上活着的 `Arc<TapShared>` 原始借用，
    // 直到 runloop 退出且 tap 被移除后才释放。
    let shared = unsafe { &*(user_info.cast::<TapShared>()) };

    if ty == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT || ty == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT {
        let port = shared.tap_port.load(Ordering::Acquire);
        if port != 0 {
            // SAFETY: `port` 为本线程持有的存活 `CFMachPortRef`。
            unsafe { CGEventTapEnable(port as CFMachPortRef, 1) };
        }
        // 禁用窗口期内的 KeyUp / FlagsChanged 会绕过本 tap，恢复后立即释放残留吞键与合成修饰键，
        // 防止被控端卡键及下次正常 KeyUp 被误吞。
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        release_all_synthetic_locked(&mut state, shared.on_event.as_ref());
        return event;
    }

    if event.is_null() {
        return event;
    }

    if ty != K_CG_EVENT_FLAGS_CHANGED && ty != K_CG_EVENT_KEY_DOWN && ty != K_CG_EVENT_KEY_UP {
        return event;
    }

    // SAFETY: `event` 非空且由 CoreGraphics 回调传入。
    let flags = unsafe { CGEventGetFlags(event) };
    let vk = if ty == K_CG_EVENT_KEY_DOWN || ty == K_CG_EVENT_KEY_UP {
        // SAFETY: `event` 非空且为键盘事件。
        unsafe { CGEventGetIntegerValueField(event, EventField::KEYBOARD_EVENT_KEYCODE) }
            .clamp(0, u16::MAX as i64) as u16
    } else {
        0
    };

    if handle_tap_input_event(shared, ty, vk, flags) {
        std::ptr::null_mut()
    } else {
        event
    }
}

/// 控制端 macOS 系统快捷键拦截器句柄（`Drop` 自动停止线程并卸载 EventTap）。
pub struct SystemShortcutTap {
    shared: Arc<TapShared>,
    thread: Option<JoinHandle<()>>,
}

impl SystemShortcutTap {
    /// 启动后台系统快捷键拦截器（默认未聚焦 `focused_sid = 0`，待同时开启 `enabled` 且绑定非零 `focused_sid` 后生效）。
    pub fn spawn(
        enabled: bool,
        exceptions: &[String],
        on_event: Arc<dyn Fn(InterceptedShortcutEvent) + Send + Sync>,
    ) -> Result<Self, String> {
        if !crate::ffi::ax_is_process_trusted() {
            return Err("未授予辅助功能权限，无法拦截系统快捷键".to_string());
        }
        let exc_set: HashSet<String> = exceptions
            .iter()
            .map(|s| normalize_shortcut_id(s))
            .filter(|s| !s.is_empty())
            .collect();
        let shared = Arc::new(TapShared {
            stop: AtomicBool::new(false),
            tap_port: AtomicUsize::new(0),
            state: Mutex::new(TapState {
                enabled,
                focused_sid: 0,
                suspended_sid: 0,
                owner_sid: 0,
                synthetic_mods_held: 0,
                active_swallowed_vks: Vec::new(),
                exceptions: exc_set,
            }),
            on_event,
        });

        let (setup_tx, setup_rx) = std::sync::mpsc::channel();
        let shared_thread = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rc-shortcut-tap".to_string())
            .spawn(move || {
                let mask: CGEventMask = (1u64 << (CGEventType::KeyDown as u32))
                    | (1u64 << (CGEventType::KeyUp as u32))
                    | (1u64 << (CGEventType::FlagsChanged as u32));
                let user_info = (Arc::as_ptr(&shared_thread) as *mut TapShared).cast::<c_void>();
                // SAFETY: `user_info` 指向本线程持有的 `Arc<TapShared>`，在下方循环退出并移除
                // runloop source 且 drop `CFMachPort` 后才会释放，生命周期严格覆盖所有回调。
                let port_ref = unsafe {
                    CGEventTapCreate(
                        K_CG_SESSION_EVENT_TAP,
                        K_CG_HEAD_INSERT_EVENT_TAP,
                        K_CG_EVENT_TAP_OPTION_DEFAULT,
                        mask,
                        shortcut_tap_callback,
                        user_info,
                    )
                };
                if port_ref.is_null() {
                    let _ = setup_tx.send(Err(
                        "CGEventTapCreate 返回空指针（请检查辅助功能/输入监控权限）".to_string(),
                    ));
                    return;
                }
                // SAFETY: `port_ref` 为 `CGEventTapCreate` 返回的 +1 `CFMachPortRef`，接管所有权。
                let mach_port = unsafe { CFMachPort::wrap_under_create_rule(port_ref) };
                let Ok(source) = mach_port.create_runloop_source(0) else {
                    let _ = setup_tx.send(Err("创建 EventTap RunLoopSource 失败".to_string()));
                    return;
                };
                let runloop = CFRunLoop::get_current();
                // SAFETY: `kCFRunLoopCommonModes` 是 CoreFoundation 全局常量模式。
                unsafe { runloop.add_source(&source, kCFRunLoopCommonModes) };
                shared_thread
                    .tap_port
                    .store(mach_port.as_concrete_TypeRef() as usize, Ordering::Release);
                // SAFETY: `mach_port` 存活且已挂入当前 RunLoop。
                unsafe { CGEventTapEnable(mach_port.as_concrete_TypeRef(), 1) };
                let _ = setup_tx.send(Ok(()));

                while !shared_thread.stop.load(Ordering::Acquire) {
                    // SAFETY: `kCFRunLoopDefaultMode` 是 CoreFoundation 全局常量模式。
                    unsafe {
                        CFRunLoop::run_in_mode(
                            kCFRunLoopDefaultMode,
                            Duration::from_millis(80),
                            false,
                        );
                    }
                }
                shared_thread.tap_port.store(0, Ordering::Release);
                // SAFETY: 禁用、移除并显式 Invalidate `CFRunLoopSource` 与 `CFMachPort`，确保退出后再无回调触发且不泄漏内核端口。
                unsafe {
                    CGEventTapEnable(mach_port.as_concrete_TypeRef(), 0);
                    runloop.remove_source(&source, kCFRunLoopCommonModes);
                    CFRunLoopSourceInvalidate(source.as_concrete_TypeRef());
                    CFMachPortInvalidate(mach_port.as_concrete_TypeRef());
                }
                drop(source);
                drop(mach_port);
            })
            .map_err(|e| format!("启动快捷键拦截线程失败: {e}"))?;

        match setup_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                shared,
                thread: Some(handle),
            }),
            Ok(Err(e)) => {
                shared.stop.store(true, Ordering::Release);
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                shared.stop.store(true, Ordering::Release);
                let _ = handle.join();
                Err("等待快捷键拦截器初始化超时".to_string())
            }
        }
    }

    /// 实时更新是否启用系统快捷键发送；关闭时自动向原 `owner_sid` 释放全部残留吞键与合成修饰键。
    pub fn set_enabled(&self, enabled: bool) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.enabled = enabled;
        if !enabled {
            release_all_synthetic_locked(&mut state, self.shared.on_event.as_ref());
        }
    }

    /// 实时更新当前获焦且可控的 S1 会话 ID（`0` 表示失焦或不可控）。
    ///
    /// 若此前已有另一 `owner_sid` 持有未释放合成键，先原子定向释放给原 `owner_sid` 再切换焦点，
    /// 彻底消除多会话切焦串台与失焦漏放。
    pub fn set_focused_session(&self, sid: u64) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.owner_sid != 0 && state.owner_sid != sid {
            release_all_synthetic_locked(&mut state, self.shared.on_event.as_ref());
        }
        if state.focused_sid != sid {
            state.suspended_sid = 0;
        }
        state.focused_sid = sid;
        if sid == 0 {
            release_all_synthetic_locked(&mut state, self.shared.on_event.as_ref());
        }
    }

    /// 当指定 `sid` 失焦、销毁或断开时调用：若 `owner_sid == sid` 立即定向释放；
    /// 仅当 `focused_sid == sid` 时清零焦点（绝不误伤已抢先获焦的新会话）。
    pub fn clear_focused_session_if_sid(&self, sid: u64) {
        if sid == 0 {
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.owner_sid == sid {
            release_all_synthetic_locked(&mut state, self.shared.on_event.as_ref());
        }
        if state.focused_sid == sid {
            state.focused_sid = 0;
            state.suspended_sid = 0;
        }
    }

    /// 显式释放指定 `sid`（或 `sid == 0` 时任意当前 `owner_sid`）持有的残留吞键与合成修饰键
    /// （供切入 `watch_only`、锁屏或断开前收口使用）。
    pub fn release_for_session(&self, sid: u64) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if sid == 0 || state.owner_sid == sid {
            release_all_synthetic_locked(&mut state, self.shared.on_event.as_ref());
        }
    }

    /// 在 S1 窗口内打开弹窗/菜单或聚焦输入框时暂停/恢复该会话的系统快捷键拦截；
    /// 暂停时立即向该 `sid` 释放可能残留的合成按键。
    pub fn set_overlay_suspended(&self, sid: u64, suspended: bool) {
        if sid == 0 {
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if suspended {
            if state.owner_sid == sid {
                release_all_synthetic_locked(&mut state, self.shared.on_event.as_ref());
            }
            if state.focused_sid == sid {
                state.suspended_sid = sid;
            }
        } else if state.suspended_sid == sid {
            state.suspended_sid = 0;
        }
    }

    /// 实时更新本地保留不转发的例外快捷键列表。
    pub fn set_exceptions(&self, exceptions: &[String]) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.exceptions.clear();
        for s in exceptions {
            let norm = normalize_shortcut_id(s);
            if !norm.is_empty() {
                state.exceptions.insert(norm);
            }
        }
    }
}

impl Drop for SystemShortcutTap {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        // 线程已完全退出，无并发回调；兜底排空可能尚未释放的合成键状态（已释放时为空操作）。
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        release_all_synthetic_locked(&mut state, self.shared.on_event.as_ref());
    }
}

#[cfg(test)]
#[path = "shortcut_tap_tests.rs"]
mod tests;
