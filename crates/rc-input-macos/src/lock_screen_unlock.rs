//! macOS 锁屏密码自动键击注入引擎（全模块 `#![deny(unsafe_code)]`）。
//!
//! 设计要点：
//! - 复用既有 `EventPoster` / `CgPoster`（`CGEventTapLocation::HID`），零新增 `unsafe`；
//! - 所有可打印 ASCII 字符（`0x20..=0x7E`）优先映射为标准 US ANSI 虚拟键码（`kVK_*` + `Shift`），
//!   规避 macOS `Secure Event Input` 锁屏框中 Unicode 注入的兼容性差异；非 ASCII 字符回退
//!   `post_unicode_utf16_chunk`；
//! - 在唤醒锁屏界面、清空旧输入、逐字注入与按下 Return 前反复检查 `cancel` 与 `is_still_locked()`，
//!   一旦检测到屏幕已被物理手动解锁立即中止，绝不将密码误注入前台应用窗口。

#![deny(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::keymap::{virtual_keycode, Key};
use crate::plan::{EventPoster, PlannedEvent};

#[inline]
fn key_code(key: Key) -> u16 {
    virtual_keycode(key).expect("every Key variant has a macOS virtual keycode")
}

/// 锁屏键击注入执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockScreenTypeOutcome {
    /// 已完成完整密码输入与回车提交（调用方继续轮询锁屏解除态）。
    Submitted,
    /// 注入前或注入途中检测到桌面已解锁（立即中止，未继续投递）。
    AlreadyUnlocked,
    /// 收到外部取消信号（如会话断开/切换）。
    Cancelled,
}

/// 锁屏键击时序参数（测试可替换为零延时，生产使用经实测的温和节拍）。
#[derive(Debug, Clone, Copy)]
pub struct LockScreenTypeTiming {
    /// 轻触 Shift 唤醒锁屏输入框后的等待总时长。
    pub wake_ui_wait: Duration,
    /// 唤醒等待期间轮询取消/已解锁的步进间隔。
    pub poll_step: Duration,
    /// `Cmd+A` + `Backspace` 清空残留后的等待时长。
    pub after_clear_wait: Duration,
    /// 密码相邻字符之间的温和节拍间隔。
    pub inter_key_delay: Duration,
}

impl Default for LockScreenTypeTiming {
    fn default() -> Self {
        Self {
            wake_ui_wait: Duration::from_millis(320),
            poll_step: Duration::from_millis(40),
            after_clear_wait: Duration::from_millis(40),
            inter_key_delay: Duration::from_millis(12),
        }
    }
}

/// 将可打印 ASCII 字符（`0x20..=0x7E`）映射为 `(macOS 虚拟键码, 是否需要 Shift)`。
#[must_use]
pub fn ascii_to_macos_keycode(ch: char) -> Option<(u16, bool)> {
    let (key, shift) = match ch {
        'a' => (Key::A, false),
        'b' => (Key::B, false),
        'c' => (Key::C, false),
        'd' => (Key::D, false),
        'e' => (Key::E, false),
        'f' => (Key::F, false),
        'g' => (Key::G, false),
        'h' => (Key::H, false),
        'i' => (Key::I, false),
        'j' => (Key::J, false),
        'k' => (Key::K, false),
        'l' => (Key::L, false),
        'm' => (Key::M, false),
        'n' => (Key::N, false),
        'o' => (Key::O, false),
        'p' => (Key::P, false),
        'q' => (Key::Q, false),
        'r' => (Key::R, false),
        's' => (Key::S, false),
        't' => (Key::T, false),
        'u' => (Key::U, false),
        'v' => (Key::V, false),
        'w' => (Key::W, false),
        'x' => (Key::X, false),
        'y' => (Key::Y, false),
        'z' => (Key::Z, false),
        'A' => (Key::A, true),
        'B' => (Key::B, true),
        'C' => (Key::C, true),
        'D' => (Key::D, true),
        'E' => (Key::E, true),
        'F' => (Key::F, true),
        'G' => (Key::G, true),
        'H' => (Key::H, true),
        'I' => (Key::I, true),
        'J' => (Key::J, true),
        'K' => (Key::K, true),
        'L' => (Key::L, true),
        'M' => (Key::M, true),
        'N' => (Key::N, true),
        'O' => (Key::O, true),
        'P' => (Key::P, true),
        'Q' => (Key::Q, true),
        'R' => (Key::R, true),
        'S' => (Key::S, true),
        'T' => (Key::T, true),
        'U' => (Key::U, true),
        'V' => (Key::V, true),
        'W' => (Key::W, true),
        'X' => (Key::X, true),
        'Y' => (Key::Y, true),
        'Z' => (Key::Z, true),
        '0' => (Key::Digit0, false),
        '1' => (Key::Digit1, false),
        '2' => (Key::Digit2, false),
        '3' => (Key::Digit3, false),
        '4' => (Key::Digit4, false),
        '5' => (Key::Digit5, false),
        '6' => (Key::Digit6, false),
        '7' => (Key::Digit7, false),
        '8' => (Key::Digit8, false),
        '9' => (Key::Digit9, false),
        ')' => (Key::Digit0, true),
        '!' => (Key::Digit1, true),
        '@' => (Key::Digit2, true),
        '#' => (Key::Digit3, true),
        '$' => (Key::Digit4, true),
        '%' => (Key::Digit5, true),
        '^' => (Key::Digit6, true),
        '&' => (Key::Digit7, true),
        '*' => (Key::Digit8, true),
        '(' => (Key::Digit9, true),
        ' ' => (Key::Space, false),
        '-' => (Key::Minus, false),
        '_' => (Key::Minus, true),
        '=' => (Key::Equal, false),
        '+' => (Key::Equal, true),
        '[' => (Key::LeftBracket, false),
        '{' => (Key::LeftBracket, true),
        ']' => (Key::RightBracket, false),
        '}' => (Key::RightBracket, true),
        '\\' => (Key::Backslash, false),
        '|' => (Key::Backslash, true),
        ';' => (Key::Semicolon, false),
        ':' => (Key::Semicolon, true),
        '\'' => (Key::Quote, false),
        '"' => (Key::Quote, true),
        '`' => (Key::Grave, false),
        '~' => (Key::Grave, true),
        ',' => (Key::Comma, false),
        '<' => (Key::Comma, true),
        '.' => (Key::Period, false),
        '>' => (Key::Period, true),
        '/' => (Key::Slash, false),
        '?' => (Key::Slash, true),
        _ => return None,
    };
    Some((key_code(key), shift))
}

fn post_tap<P: EventPoster>(poster: &mut P, keycode: u16) -> Result<(), String> {
    poster
        .post(&PlannedEvent::Key {
            keycode,
            pressed: true,
        })
        .map_err(|e| format!("注入按键按下失败: {e}"))?;
    poster
        .post(&PlannedEvent::Key {
            keycode,
            pressed: false,
        })
        .map_err(|e| format!("注入按键抬起失败: {e}"))
}

fn post_combo<P: EventPoster>(
    poster: &mut P,
    modifier_keycode: u16,
    keycode: u16,
) -> Result<(), String> {
    poster
        .post(&PlannedEvent::Key {
            keycode: modifier_keycode,
            pressed: true,
        })
        .map_err(|e| format!("注入修饰键按下失败: {e}"))?;
    let body_res = post_tap(poster, keycode);
    let rel_res = poster
        .post(&PlannedEvent::Key {
            keycode: modifier_keycode,
            pressed: false,
        })
        .map_err(|e| format!("注入修饰键抬起失败: {e}"));
    body_res?;
    rel_res
}

fn wait_interruptible(
    total: Duration,
    step: Duration,
    cancel: &AtomicBool,
    is_still_locked: &mut impl FnMut() -> bool,
) -> Option<LockScreenTypeOutcome> {
    if total.is_zero() {
        if cancel.load(Ordering::Acquire) {
            return Some(LockScreenTypeOutcome::Cancelled);
        }
        if !is_still_locked() {
            return Some(LockScreenTypeOutcome::AlreadyUnlocked);
        }
        return None;
    }
    let chunk = step.max(Duration::from_millis(5));
    let mut elapsed = Duration::ZERO;
    while elapsed < total {
        if cancel.load(Ordering::Acquire) {
            return Some(LockScreenTypeOutcome::Cancelled);
        }
        if !is_still_locked() {
            return Some(LockScreenTypeOutcome::AlreadyUnlocked);
        }
        let sleep_for = (total - elapsed).min(chunk);
        std::thread::sleep(sleep_for);
        elapsed += sleep_for;
    }
    if cancel.load(Ordering::Acquire) {
        return Some(LockScreenTypeOutcome::Cancelled);
    }
    if !is_still_locked() {
        return Some(LockScreenTypeOutcome::AlreadyUnlocked);
    }
    None
}

/// 将密码经指定 `EventPoster` 注入锁屏输入框并提交 Return。
///
/// 在每个关键阶段均复检 `cancel` 与 `is_still_locked()`，防止桌面提前物理解锁后误把密码打进普通应用。
pub fn type_password_with_poster<P: EventPoster>(
    poster: &mut P,
    password: &str,
    cancel: &AtomicBool,
    mut is_still_locked: impl FnMut() -> bool,
    timing: LockScreenTypeTiming,
) -> Result<LockScreenTypeOutcome, String> {
    if cancel.load(Ordering::Acquire) {
        return Ok(LockScreenTypeOutcome::Cancelled);
    }
    if !is_still_locked() {
        return Ok(LockScreenTypeOutcome::AlreadyUnlocked);
    }

    // 1. 轻触 LeftShift 唤醒屏保并激活锁屏密码框（非破坏性，不取消系统界面）。
    post_tap(poster, key_code(Key::LeftShift))?;
    if let Some(early) = wait_interruptible(
        timing.wake_ui_wait,
        timing.poll_step,
        cancel,
        &mut is_still_locked,
    ) {
        return Ok(early);
    }

    // 2. 清空锁屏框内可能存在的残留字符（Cmd+A + Backspace）。
    post_combo(poster, key_code(Key::LeftCommand), key_code(Key::A))?;
    post_tap(poster, key_code(Key::Backspace))?;
    if let Some(early) = wait_interruptible(
        timing.after_clear_wait,
        timing.poll_step,
        cancel,
        &mut is_still_locked,
    ) {
        return Ok(early);
    }

    // 3. 逐字符注入密码：每个字符前均复检 cancel 与锁屏态（零盲窗防漏入前景应用），
    //    ASCII 走原生键码（+ Shift），非 ASCII 回退 UTF-16 Unicode 注入。
    let shift_code = key_code(Key::LeftShift);
    for ch in password.chars() {
        if cancel.load(Ordering::Acquire) {
            return Ok(LockScreenTypeOutcome::Cancelled);
        }
        if !is_still_locked() {
            return Ok(LockScreenTypeOutcome::AlreadyUnlocked);
        }
        if let Some((keycode, needs_shift)) = ascii_to_macos_keycode(ch) {
            if needs_shift {
                post_combo(poster, shift_code, keycode)?;
            } else {
                post_tap(poster, keycode)?;
            }
        } else {
            let mut buf = [0u16; 2];
            let units = ch.encode_utf16(&mut buf);
            poster
                .post_unicode_utf16_chunk(units)
                .map_err(|e| format!("注入 Unicode 密码字符失败: {e}"))?;
        }
        if !timing.inter_key_delay.is_zero() {
            std::thread::sleep(timing.inter_key_delay);
        }
    }

    // 4. 按 Return 前最后一次确认仍处于锁屏态，防止末瞬解锁误触发前景按钮。
    if cancel.load(Ordering::Acquire) {
        return Ok(LockScreenTypeOutcome::Cancelled);
    }
    if !is_still_locked() {
        return Ok(LockScreenTypeOutcome::AlreadyUnlocked);
    }
    post_tap(poster, key_code(Key::Return))?;
    Ok(LockScreenTypeOutcome::Submitted)
}

/// 生产入口：校验辅助功能授权并经 `CgPoster` 向 macOS 锁屏界面注入密码与 Return。
#[cfg(target_os = "macos")]
pub fn type_password_into_lock_screen(
    password: &str,
    cancel: &AtomicBool,
    is_still_locked: impl FnMut() -> bool,
) -> Result<LockScreenTypeOutcome, String> {
    if !crate::ffi::ax_is_process_trusted() {
        return Err("被控端缺少辅助功能权限，无法远程输入密码解锁".to_string());
    }
    let mut poster = crate::ffi::CgPoster::new_with_forced_caps_lock_off()
        .map_err(|e| format!("初始化系统键鼠注入器失败: {e}"))?;
    type_password_with_poster(
        &mut poster,
        password,
        cancel,
        is_still_locked,
        LockScreenTypeTiming::default(),
    )
}

#[cfg(test)]
#[path = "lock_screen_unlock_tests.rs"]
mod tests;
