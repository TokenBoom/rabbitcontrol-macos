//! `rc-host-agent` 远程重启 / 关机协调器与事件泵（拆分独立文件，保持 `event_pump.rs`/`host_lifecycle.rs` 精简）。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_platform_macos::power_prompt::{
    dismiss_power_confirm_prompt, show_power_confirm_prompt, update_power_confirm_countdown,
    PowerPromptDecision,
};
use rc_session::proto::ByeReason;
use rc_ui::host_bridge::HostHandle;
use rc_ui::platform::{PowerActionCapability, PowerActionKind};
use rc_ui::power_coordinator::{
    CoordinatorEffect, HostPowerCoordinator, HostPowerPhase, HostPowerPolicyContext,
    IncomingPowerRequest,
};
use rc_ui::service_ipc::ServiceSessionType;
use rc_ui::signal_client::{
    DevicePowerCapabilityEvent, PowerActionStatusEvent, SignalClientHandle,
};

use crate::agent_state::{AgentInner, MAX_PENDING_DEVICE_EVENTS};

/// 后台电源执行线程向主循环回传结果的并发队列。
pub(crate) type PowerExecOutcomeQueue = Arc<Mutex<VecDeque<(String, Result<(), String>)>>>;

/// `rc-host-agent` 持有的远程电源运行时状态。
pub(crate) struct AgentPowerState {
    pub(crate) coordinator: HostPowerCoordinator,
    pub(crate) prompt_decisions: Arc<Mutex<VecDeque<PowerPromptDecision>>>,
    pub(crate) pending_device_power_events: VecDeque<DevicePowerCapabilityEvent>,
    pub(crate) pending_power_status_events: VecDeque<PowerActionStatusEvent>,
    pub(crate) exec_outcomes: PowerExecOutcomeQueue,
}

impl Default for AgentPowerState {
    fn default() -> Self {
        Self {
            coordinator: HostPowerCoordinator::new(),
            prompt_decisions: Arc::new(Mutex::new(VecDeque::new())),
            pending_device_power_events: VecDeque::new(),
            pending_power_status_events: VecDeque::new(),
            exec_outcomes: Arc::new(Mutex::new(VecDeque::new())),
        }
    }
}

impl AgentPowerState {
    /// 登出、账号被踢或进程退出时清空全部在途电源状态并关闭本地倒计时确认窗。
    pub(crate) fn reset_and_dismiss(&mut self) {
        self.coordinator = HostPowerCoordinator::new();
        self.prompt_decisions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending_device_power_events.clear();
        self.pending_power_status_events.clear();
        self.exec_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        dismiss_power_confirm_prompt(None);
    }
}

/// 待在释放 `agent` 锁后异步执行的系统电源提交任务。
pub(crate) struct PendingPowerCommit {
    pub(crate) request_id: String,
    pub(crate) action: PowerActionKind,
    pub(crate) force: bool,
    pub(crate) retired_host: Option<HostHandle>,
    pub(crate) exec_outcomes: PowerExecOutcomeQueue,
    pub(crate) wake_loop: Option<crate::agent_state::AgentWaker>,
}

/// 计算当前是否向信令服务端宣告 `power_control_capable = true`。
#[must_use]
pub(crate) fn compute_power_control_capable(
    allow_remote_power: bool,
    allow_owner_control: bool,
) -> bool {
    allow_remote_power
        && allow_owner_control
        && matches!(
            rc_ui::platform::power_action_capability(),
            PowerActionCapability::Supported
        )
}

impl AgentInner {
    pub(crate) fn sync_signal_power_capable(&self) {
        if let Some(ref sig) = self.signal {
            let capable = compute_power_control_capable(
                self.prefs.allow_remote_power,
                self.allow_owner_control,
            );
            let _ = sig.set_power_control_capable(capable);
        }
    }

    pub(crate) fn enqueue_device_power_event(&mut self, ev: DevicePowerCapabilityEvent) {
        if self.power.pending_device_power_events.len() >= MAX_PENDING_DEVICE_EVENTS {
            self.power.pending_device_power_events.pop_front();
        }
        self.power.pending_device_power_events.push_back(ev);
    }

    pub(crate) fn enqueue_power_status_event(&mut self, ev: PowerActionStatusEvent) {
        if self.power.pending_power_status_events.len() >= MAX_PENDING_DEVICE_EVENTS {
            self.power.pending_power_status_events.pop_front();
        }
        self.power.pending_power_status_events.push_back(ev);
    }

    /// 在 `pump_events` 中非阻塞处理远程电源入站指令、取消、本地弹窗回调、倒计时与执行结果回传。
    pub(crate) fn pump_power_events(
        &mut self,
        sig: &Arc<SignalClientHandle>,
        now: Instant,
        revoked: bool,
    ) -> Option<PendingPowerCommit> {
        let mut all_effects: Vec<CoordinatorEffect> = Vec::new();

        // 1) 回收入站能力与控制端状态事件（供前台 GUI 经 DrainPowerEvents 消费）
        while let Some(ev) = sig.try_recv_device_power_status() {
            if !revoked {
                self.enqueue_device_power_event(ev);
            }
        }
        while let Some(ev) = sig.try_recv_power_action_status() {
            if !revoked {
                self.enqueue_power_status_event(ev);
            }
        }

        // 2) 消费后台执行线程回传的 execute_power_action 失败/完成状态
        let finished_execs: Vec<(String, Result<(), String>)> = self
            .power
            .exec_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for (req_id, res) in finished_execs {
            match res {
                Ok(()) => self.power.coordinator.mark_execution_dispatched(&req_id),
                Err(err) => {
                    eprintln!("[rc-host-agent] 执行远程电源操作失败 (req={req_id}): {err}");
                    let effs = self.power.coordinator.mark_execution_failed(&req_id, &err);
                    all_effects.extend(effs);
                }
            }
        }

        // 3) 消费原生倒计时确认窗交互回调
        let decisions: Vec<PowerPromptDecision> = self
            .power
            .prompt_decisions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for dec in decisions {
            match dec {
                PowerPromptDecision::ConfirmNow { request_id } => {
                    let allow = self.prefs.allow_remote_power && self.allow_owner_control;
                    let effs = self
                        .power
                        .coordinator
                        .confirm_now_by_host(&request_id, allow);
                    if !allow && effs.is_empty() {
                        eprintln!(
                            "[rc-host-agent] 本地确认立即执行时远程电源开关已关闭，已中止 (req={request_id})"
                        );
                    }
                    all_effects.extend(effs);
                }
                PowerPromptDecision::Cancel { request_id } => {
                    all_effects.extend(self.power.coordinator.cancel_by_host(&request_id));
                }
            }
        }

        // 4) 消费信令下发的入站远程电源指令与取消指令
        while let Some(ev) = sig.try_recv_power_action() {
            if revoked {
                continue;
            }
            let Some(action) = PowerActionKind::parse(&ev.action) else {
                let target_id = self.device_id.clone().unwrap_or_default();
                let _ = sig.send_power_action_ack(
                    &ev.request_id,
                    &target_id,
                    false,
                    "rejected",
                    0,
                    Some("invalid_input"),
                    "不支持的电源操作类型",
                );
                continue;
            };
            let is_locked_or_prelogin = self.session_type == ServiceSessionType::LoginWindow
                || rc_ui::platform::is_screen_locked();
            let policy = HostPowerPolicyContext {
                allow_remote_power: self.prefs.allow_remote_power && self.allow_owner_control,
                confirm_remote_power_when_active: self.prefs.confirm_remote_power_when_active,
                is_locked_or_prelogin,
                capability: rc_ui::platform::power_action_capability(),
            };
            let req = IncomingPowerRequest {
                request_id: ev.request_id,
                requester_device_id: ev.requester_device_id,
                requester_hostname: ev.requester_hostname,
                action,
                delay_secs: ev.delay_secs,
                force: ev.force,
            };
            all_effects.extend(
                self.power
                    .coordinator
                    .on_incoming_request(req, &policy, now),
            );
        }

        while let Some(cancel) = sig.try_recv_power_action_cancel() {
            all_effects.extend(
                self.power
                    .coordinator
                    .cancel_by_controller(&cancel.request_id),
            );
        }

        // 5) 推进倒计时状态机
        let allow_now = self.prefs.allow_remote_power && self.allow_owner_control;
        let phase_before = self.power.coordinator.phase(now);
        let tick_effs = self.power.coordinator.tick(now, allow_now);
        if !allow_now
            && tick_effs.is_empty()
            && !matches!(phase_before, HostPowerPhase::Idle)
            && matches!(self.power.coordinator.phase(now), HostPowerPhase::Idle)
        {
            eprintln!("[rc-host-agent] 快路径远程电源宽限期内本机开关已关闭，已本地中止 ({phase_before:?})");
        }
        all_effects.extend(tick_effs);

        // 6) 执行所有副作用
        let target_id = self.device_id.clone().unwrap_or_default();
        let mut commit_out: Option<PendingPowerCommit> = None;

        for effect in all_effects {
            match effect {
                CoordinatorEffect::SendAck {
                    request_id,
                    ok,
                    status,
                    effective_delay_secs,
                    code,
                    message,
                } => {
                    let _ = sig.send_power_action_ack(
                        &request_id,
                        &target_id,
                        ok,
                        status,
                        effective_delay_secs,
                        code,
                        &message,
                    );
                }
                CoordinatorEffect::SendStatus {
                    request_id,
                    status,
                    code,
                    message,
                } => {
                    let _ = sig.send_power_action_status(
                        &request_id,
                        &target_id,
                        status,
                        code,
                        &message,
                    );
                }
                CoordinatorEffect::ShowConfirmDialog {
                    request_id,
                    requester_label,
                    action,
                    countdown_secs,
                } => {
                    let decisions_q = Arc::clone(&self.power.prompt_decisions);
                    let waker_opt = self.event_waker.clone();
                    show_power_confirm_prompt(
                        request_id,
                        requester_label,
                        action,
                        countdown_secs,
                        Arc::new(move |dec| {
                            decisions_q
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push_back(dec);
                            if let Some(ref waker) = waker_opt {
                                waker();
                            }
                        }),
                    );
                }
                CoordinatorEffect::UpdateConfirmCountdown {
                    request_id,
                    remaining_secs,
                } => {
                    update_power_confirm_countdown(&request_id, remaining_secs);
                }
                CoordinatorEffect::DismissConfirmDialog { request_id } => {
                    dismiss_power_confirm_prompt(Some(&request_id));
                }
                CoordinatorEffect::CommitExecute {
                    request_id,
                    action,
                    force,
                } => {
                    // 摘除当前 HostHandle，在锁外后台线程先刷出 ByeReason 再执行特权重启/关机；
                    // 若执行失败，event_pump 5s 自动重连会重新拉起 HostHandle。
                    self.cancel_active_spawn();
                    let retired_host = self.host.take();
                    if retired_host.is_some() {
                        self.clear_host_runtime_fields("", self.degraded_permissions);
                        self.last_host_retry_at = Some(now);
                    }
                    commit_out = Some(PendingPowerCommit {
                        request_id,
                        action,
                        force,
                        retired_host,
                        exec_outcomes: Arc::clone(&self.power.exec_outcomes),
                        wake_loop: self.event_waker.clone(),
                    });
                }
            }
        }

        commit_out
    }
}

/// 在独立后台线程中优雅断开活跃被控会话（刷出 `ByeReason`）后调用 `execute_power_action`。
pub(crate) fn spawn_power_commit_async(commit: PendingPowerCommit) {
    let PendingPowerCommit {
        request_id,
        action,
        force,
        mut retired_host,
        exec_outcomes,
        wake_loop,
    } = commit;
    let bye_reason = match action {
        PowerActionKind::Reboot => ByeReason::SessionSwitching,
        PowerActionKind::Shutdown => ByeReason::Normal,
    };
    let req_id_for_err = request_id.clone();
    let outcomes_for_err = Arc::clone(&exec_outcomes);
    let waker_for_err = wake_loop.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("rc-agent-power-exec".to_string())
        .spawn(move || {
            if let Some(ref mut host) = retired_host {
                host.stop_with_reason(bye_reason);
            }
            // 无论是否存在活跃媒体会话，均留出短暂窗口确保 power_action_status(executing) 与 Bye 帧刷出。
            std::thread::sleep(Duration::from_millis(120));
            let res = rc_ui::platform::execute_power_action(action, force);
            exec_outcomes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back((request_id, res));
            if let Some(waker) = wake_loop {
                waker();
            }
        })
    {
        outcomes_for_err
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back((
                req_id_for_err,
                Err(format!("启动远程电源执行线程失败：{err}")),
            ));
        if let Some(waker) = waker_for_err {
            waker();
        }
    }
}
