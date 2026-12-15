//! 把 [`rc_input`] 的事件桥接到本 crate 的 [`Injector`]（T10 适配层）。
//!
//! 职责只有**翻译**：远控端发来的归一化事件（0..65535 坐标、Set 1
//! 扫描码）还原成本 crate 的全局坐标 / 逻辑键事件，再交给既有的
//! 注入链路（[`Injector`] → [`plan`] → `EventPoster`）。权限预检、
//! 坐标钳制、滚动取整等防御都在既有链路里，本层不重复实现。
//!
//! # 坐标映射（I4 反归一化）
//!
//! 构造时从 [`Injector::screen_bounds`] 取**全部在线显示器的联合边界**
//! （原点可为负——左侧副屏），把 `0..=65535` 线性铺进该边界；
//! [`rc_input::InputInjector::set_screen_size`] 覆盖宽高（保留原点）。
//!
//! # 已知限制（见任务卡 / concerns）
//!
//! - `X1`/`X2` 侧键：CGEvent 路径只有左/右/中三键（[`PointerButtonKind`]），
//!   显式返回错误而不是静默丢弃。错误自 2026-11-21 起在批内隔离
//!   （同 `rc_input::InputChannel::pump_receiver` 语义）：单条翻译 /
//!   投递失败只记首错，同批剩余事件继续处理，兄弟事件（含松键）
//!   不再随批蒸发；
//! - 按钮事件不带坐标（线格式如此）：用批内最近一次移动的位置；
//!   尚无移动时退到屏幕中心（TODO：接入 `CGEventSourceMousePosition`
//!   读真实光标）。

use crate::error::InputError;
use crate::event::{InputEvent as MacEvent, PointerButtonKind};
use crate::injector::Injector;
use crate::plan::{EventPoster, ScreenBounds};
use crate::scancode::key_from_set1;
use rc_input::{InputEvent, InputInjector, MouseButton};
use rc_types::{Error, Result};

/// [`rc_input::InputInjector`] 的 macOS 实现：包装本 crate 的 [`Injector`]。
///
/// 泛型 [`EventPoster`] 沿用 [`Injector`] 的注入缝——测试用假投递器
/// 即可验证全链路翻译，真投递（`CgPoster`）需要辅助功能授权。
/// trait 超特征要求 `Send`，因此实现要求 `P: Send`（`CgPoster` 的
/// `Send` 见 `ffi` 模块的 SAFETY 说明）。
pub struct InputBridge<P: EventPoster + Send = crate::ffi::CgPoster> {
    injector: Injector<P>,
    /// 联合边界的原点（多显示器负象限，反归一化的平移分量）。
    origin: (f64, f64),
    /// 映射目标宽高（点），构造时取自屏幕边界，可被 `set_screen_size` 覆盖。
    size: (f64, f64),
    /// 批内最近一次指针位置（按钮事件的坐标兜底）。
    last_pos: Option<(f64, f64)>,
}

impl InputBridge<crate::ffi::CgPoster> {
    /// 生产构造：走 [`Injector::new`]（辅助功能预检 → CGEventSource →
    /// 屏幕联合边界）。未授权立即返回 [`InputError::NotTrusted`]。
    pub fn new() -> Result<Self, InputError> {
        let injector = Injector::new()?;
        Ok(Self::from_injector(injector))
    }

    /// 生产构造（主显示器模式）：走 [`Injector::for_main_display`]，使归一化坐标
    /// `0..=65535` 精确映射到主显示器边界（与 `SckConfig { display: 0 }` 对齐）。
    pub fn for_main_display() -> Result<Self, InputError> {
        let injector = Injector::for_main_display()?;
        Ok(Self::from_injector(injector))
    }
}

impl<P: EventPoster + Send> InputBridge<P> {
    /// 由现成注入器组装（测试 / 上层已持有注入器时用）。
    pub fn from_injector(injector: Injector<P>) -> Self {
        let b = injector.screen_bounds();
        Self {
            injector,
            origin: (b.x, b.y),
            size: (b.width, b.height),
            last_pos: None,
        }
    }

    /// 归一化坐标 `0..=65535` → 联合边界内的全局坐标（点）。
    ///
    /// `0 ↦ origin`、`65535 ↦ origin + size - 1`（与 [`rc_input`] 的
    /// `normalize_coord/denormalize_coord` 端点约定一致）。
    fn map_point(&self, x: u16, y: u16) -> (f64, f64) {
        let fx = self.origin.0 + (f64::from(x) / 65535.0) * (self.size.0 - 1.0).max(0.0);
        let fy = self.origin.1 + (f64::from(y) / 65535.0) * (self.size.1 - 1.0).max(0.0);
        (fx, fy)
    }

    /// 当前映射目标（诊断 / 测试）。
    pub fn screen_bounds(&self) -> ScreenBounds {
        ScreenBounds::new(self.origin.0, self.origin.1, self.size.0, self.size.1)
    }

    /// 单条事件翻译（更新 `last_pos`）。`Sync` 翻译为 `None`（无注入语义）。
    fn convert(&mut self, ev: &InputEvent) -> std::result::Result<Option<MacEvent>, Error> {
        match ev {
            InputEvent::MouseMove { x, y } => {
                let (px, py) = self.map_point(*x, *y);
                self.last_pos = Some((px, py));
                Ok(Some(MacEvent::PointerMove { x: px, y: py }))
            }
            InputEvent::MouseButton { button, pressed } => {
                let kind = match button {
                    MouseButton::Left => PointerButtonKind::Left,
                    MouseButton::Right => PointerButtonKind::Right,
                    MouseButton::Middle => PointerButtonKind::Middle,
                    MouseButton::X1 | MouseButton::X2 => {
                        return Err(Error::InvalidConfig(format!(
                            "macOS CGEvent 注入路径不支持侧键 {button:?}（PointerButtonKind 只有左/右/中）"
                        )));
                    }
                };
                // 线格式的按钮事件不带坐标：优先用批内最近移动位置，其次查询系统真实光标，
                // 不可用时再退到屏幕中心（离线单测与无窗口服务兜底）。
                let (x, y) = self
                    .last_pos
                    .or_else(|| self.injector.current_cursor_position())
                    .unwrap_or_else(|| {
                        (
                            self.origin.0 + self.size.0 / 2.0,
                            self.origin.1 + self.size.1 / 2.0,
                        )
                    });
                Ok(Some(MacEvent::PointerButton {
                    button: kind,
                    pressed: *pressed,
                    x,
                    y,
                }))
            }
            InputEvent::MouseWheel { delta, horizontal } => {
                // rc-input：delta>0 垂直=向上、水平=向右；
                // 本 crate：dy>0 向上、dx>0 向左 → 水平翻符号。
                // 量纲直传：rc-input 的 MouseWheel.delta 规范单位是**行**
                // （见 InputEvent::MouseWheel 文档）——macOS CG 行单位直传，
                // Windows 端 WHEEL_DELTA=120/格在 rc-input-win 除以 120
                // 归一为行，两端汇到本层都是行，注入侧按 LINE 单位投递。
                let (dx, dy) = if *horizontal {
                    (-f64::from(*delta), 0.0)
                } else {
                    (0.0, f64::from(*delta))
                };
                Ok(Some(MacEvent::PointerScroll { dx, dy }))
            }
            InputEvent::MouseWheelPixel { dx, dy } => {
                // MouseWheelPixel 与 CGEvent PIXEL 坐标系一致（dy>0 向上、dx>0 向左），直传。
                Ok(Some(MacEvent::PointerPixelScroll { dx: *dx, dy: *dy }))
            }
            InputEvent::Key {
                scancode, pressed, ..
            } => {
                // modifiers 字段无需处理（I8）：修饰键本身以独立 Key 事件
                // 到达并逐个注入，接收端不推断状态。
                let key = key_from_set1(*scancode).ok_or_else(|| Error::Protocol {
                    offset: 0,
                    msg: format!("unknown Set-1 scancode 0x{scancode:04X} (macOS 键表未覆盖)"),
                })?;
                Ok(Some(MacEvent::Key {
                    key,
                    pressed: *pressed,
                }))
            }
            InputEvent::Sync => Ok(None),
        }
    }
}

impl<P: EventPoster + Send> InputInjector for InputBridge<P> {
    /// 批内错误隔离（与 `rc_input::InputChannel::pump_receiver` 同语义）：
    /// 单条 convert / 注入失败**不提前返回**——失败只记首个错误，同批
    /// 剩余事件（可能含松键，被吞 = 用户端永久卡键）继续翻译注入，
    /// 批处理完后返回首个错误；失败事件本身不可恢复（翻译已拒 / 投递
    /// 已试过），就地丢弃、只报这一次错，不缓存重试。
    fn inject(&mut self, events: &[InputEvent]) -> Result<()> {
        let mut first_err: Option<Error> = None;
        for ev in events {
            // convert 失败：记首错后继续本批剩余事件（Sync → None 无注入语义）。
            let mac = match self.convert(ev) {
                Ok(mac) => mac,
                Err(e) => {
                    first_err.get_or_insert(e);
                    continue;
                }
            };
            // 注入失败：同样只记首错，不阻断同批兄弟事件。
            if let Some(mac) = mac {
                if let Err(e) = self.injector.inject(mac) {
                    first_err
                        .get_or_insert(Error::InvalidConfig(format!("macOS inject failed: {e}")));
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    fn set_screen_size(&mut self, w: u32, h: u32) {
        let wf = f64::from(w);
        let hf = f64::from(h);
        self.size = (wf, hf);
        self.injector
            .set_screen_bounds(ScreenBounds::new(self.origin.0, self.origin.1, wf, hf));
    }

    fn set_screen_bounds(&mut self, origin_x: f64, origin_y: f64, w: u32, h: u32) {
        let wf = f64::from(w);
        let hf = f64::from(h);
        self.origin = (origin_x, origin_y);
        self.size = (wf, hf);
        self.injector
            .set_screen_bounds(ScreenBounds::new(origin_x, origin_y, wf, hf));
    }

    fn inject_unicode_text(&mut self, text: &str) -> Result<()> {
        self.injector
            .inject_unicode_text(text)
            .map_err(|e| Error::InvalidConfig(format!("macOS unicode inject failed: {e}")))
    }

    fn sync_lock_state(
        &mut self,
        caps_lock: Option<bool>,
        _num_lock: Option<bool>,
        _scroll_lock: Option<bool>,
    ) -> Result<Option<rc_input::KeyboardLockState>> {
        let state = self
            .injector
            .sync_caps_lock(caps_lock)
            .map_err(|e| Error::InvalidConfig(format!("macOS caps_lock sync failed: {e}")))?;
        Ok(state.map(|caps| rc_input::KeyboardLockState {
            caps_lock: caps,
            num_lock: false,
            scroll_lock: false,
        }))
    }

    fn release_all_held(&mut self) -> Result<()> {
        self.injector
            .release_all_held()
            .map_err(|e| Error::InvalidConfig(format!("macOS release_all_held failed: {e}")))
    }
}

#[cfg(test)]
#[path = "bridge_tests.rs"]
mod tests;
