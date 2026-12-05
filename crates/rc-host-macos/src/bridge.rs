//! 会话线程 ⇄ 主线程的审批桥（纯标准库同步原语，无 AppKit 依赖，全平台可测）。
//!
//! 会话侧 [`SessionSide`] 实现 [`ConnectionApprover`]，三方法全部非阻塞立即返回（U2），
//! 保证审批弹窗等待期间会话驱动循环继续泵网络事件；主线程侧 [`UiSide`] 在
//! `TrayHost::run` 的手泵循环中轮询在途请求并回写机主裁决。

#![deny(unsafe_code)]

use std::sync::{Arc, Mutex};

use rc_session::auth::{ApprovalRequest, ApprovalVerdict, ConnectionApprover};

/// 审批桥的共享内部状态（同一时刻至多一个在途请求）。
#[derive(Debug, Default)]
struct BridgeInner {
    /// 是否有在途审批（用于防重复 submit 与 cancel 幂等判定）。
    in_flight: bool,
    /// 单调递增的请求代次（每次 `submit` 递增 1，用于把 `UiSide::resolve` 绑定到
    /// `take_request` 取走的那次请求，防止过期弹窗裁决误判到后续新连接）。
    generation: u64,
    /// 待 UI 侧取走的连接审批请求。
    pending_request: Option<ApprovalRequest>,
    /// 待会话侧取走的机主裁决。
    verdict: Option<ApprovalVerdict>,
    /// 待 UI 侧感知的撤销标记（`take_cancel` 取走后复位）。
    cancelled: bool,
}

/// 会话线程 ⇄ 主线程的审批通道桥。
///
/// 构造后通过 [`ApprovalBridge::ui_side`] 取得主线程侧句柄，通过
/// [`ApprovalBridge::session_side`] 取得会话侧句柄（`Send`）。
#[derive(Debug, Default, Clone)]
pub struct ApprovalBridge {
    inner: Arc<Mutex<BridgeInner>>,
}

impl ApprovalBridge {
    /// 创建一个新的空闲审批桥。
    pub fn new() -> Self {
        Self::default()
    }

    /// 取得会话侧句柄（实现 [`ConnectionApprover`]，可跨线程发送至会话线程）。
    pub fn session_side(self) -> SessionSide {
        SessionSide { inner: self.inner }
    }

    /// 取得主线程 UI 侧句柄（用于手泵事件循环取请求、回写裁决与感知撤销）。
    pub fn ui_side(&self) -> UiSide {
        UiSide {
            inner: Arc::clone(&self.inner),
            taken_gen: None,
        }
    }
}

/// 审批桥的会话侧句柄：实现 [`ConnectionApprover`]，三方法全部非阻塞。
#[derive(Debug, Clone)]
pub struct SessionSide {
    inner: Arc<Mutex<BridgeInner>>,
}

impl ConnectionApprover for SessionSide {
    fn submit(&mut self, req: &ApprovalRequest) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(
            !guard.in_flight,
            "ApprovalBridge::submit called while another request is already in flight"
        );
        guard.generation = guard.generation.wrapping_add(1);
        guard.in_flight = true;
        guard.pending_request = Some(req.clone());
        guard.verdict = None;
        guard.cancelled = false;
    }

    fn poll_verdict(&mut self) -> Option<ApprovalVerdict> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let verdict = guard.verdict.take()?;
        guard.in_flight = false;
        Some(verdict)
    }

    fn cancel(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.in_flight {
            guard.in_flight = false;
            guard.pending_request = None;
            guard.verdict = None;
            guard.cancelled = true;
        }
    }
}

/// 审批桥的主线程 UI 侧句柄。
#[derive(Debug)]
pub struct UiSide {
    inner: Arc<Mutex<BridgeInner>>,
    /// 最近一次 `take_request` 取走的请求代次（`resolve` 消费后清空）。
    taken_gen: Option<u64>,
}

impl UiSide {
    /// 非阻塞取走待审批请求（同一时刻至多一个在途；取走后清空槽位并记录代次）。
    pub fn take_request(&mut self) -> Option<ApprovalRequest> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let req = guard.pending_request.take()?;
        self.taken_gen = Some(guard.generation);
        Some(req)
    }

    /// 回写机主裁决（点击「接受」或「拒绝」后调用）。
    ///
    /// 仅当当前仍在途且代次与最近一次 `take_request` 匹配时生效，避免已取消/超时
    /// 弹窗的迟到点击误把裁决套用到后续新连接上。
    pub fn resolve(&mut self, verdict: ApprovalVerdict) {
        let taken = self.taken_gen.take();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.in_flight && Some(guard.generation) == taken {
            guard.verdict = Some(verdict);
        }
    }

    /// 查询是否有待处理的撤销信号（client 在等待期断开或审批超时）；
    /// 返回 `true` 一次后自动复位为 `false`。
    pub fn take_cancel(&mut self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut guard.cancelled, false)
    }
}

#[cfg(test)]
#[path = "bridge_tests.rs"]
mod tests;
