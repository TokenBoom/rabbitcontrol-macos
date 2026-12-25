//! 独立模式（非系统代理模式）下 `rc-ui` 的远程重启 / 关机协调器与弹窗泵。
//!
//! 复用 `rc_ui::power_coordinator::HostPowerCoordinator`、`rc_platform_macos::power_prompt` 与
//! `rc_ui::platform::execute_power_action`，与 `rc-host-agent` 保持 100% 一致的策略矩阵、
//! `ByeReason` 刷出、锁屏判断与登出清理语义；当未安装 `rc-daemon` 时由协调器按
//! `PowerActionCapability::RequiresService` 拒绝并返回统一引导文案。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_platform_macos::power_prompt::{
    dismiss_power_confirm_prompt, show_power_confirm_prompt, update_power_confirm_countdown,
    PowerPromptDecision,
};
use rc_session::proto::ByeReason;
use rc_ui::platform::{PowerActionCapability, PowerActionKind};
use rc_ui::power_coordinator::{
    CoordinatorEffect, HostPowerCoordinator, HostPowerPhase, HostPowerPolicyContext,
    IncomingPowerRequest,
};
use rc_ui::signal_client::SignalClientHandle;

use crate::state::AppState;

type ExecOutcomeQueue = Arc<Mutex<VecDeque<(String, Result<(), String>)>>>;

pub(crate) struct StandalonePowerRuntime {
    coordinator: HostPowerCoordinator,
    prompt_decisions: Arc<Mutex<VecDeque<PowerPromptDecision>>>,
    exec_outcomes: ExecOutcomeQueue,
    active_signal_ptr: usize,
}

impl StandalonePowerRuntime {
    pub(crate) fn new() -> Self {
        Self {
            coordinator: HostPowerCoordinator::new(),
            prompt_decisions: Arc::new(Mutex::new(VecDeque::new())),
            exec_outcomes: Arc::new(Mutex::new(VecDeque::new())),
            active_signal_ptr: 0,
        }
    }

    pub(crate) fn reset_if_active(&mut self) {
        if self.active_signal_ptr != 0
            || !matches!(self.coordinator.phase(Instant::now()), HostPowerPhase::Idle)
        {
            self.reset_and_dismiss();
        }
    }

    pub(crate) fn reset_and_dismiss(&mut self) {
        self.coordinator = HostPowerCoordinator::new();
        self.prompt_decisions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.exec_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.active_signal_ptr = 0;
        dismiss_power_confirm_prompt(None);
    }

    pub(crate) fn pump(&mut self, state: &AppState, sig: &Arc<SignalClientHandle>, now: Instant) {
        if state.auth.current_session().is_none() {
            while sig.try_recv_power_action().is_some() {}
            while sig.try_recv_power_action_cancel().is_some() {}
            if self.active_signal_ptr != 0
                || !matches!(self.coordinator.phase(now), HostPowerPhase::Idle)
            {
                self.reset_and_dismiss();
            }
            return;
        }
        let sig_ptr = Arc::as_ptr(sig) as usize;
        if self.active_signal_ptr != 0 && self.active_signal_ptr != sig_ptr {
            self.reset_and_dismiss();
        }
        self.active_signal_ptr = sig_ptr;

        let (allow_remote_power, confirm_when_active) = {
            let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
            (
                prefs.allow_remote_power,
                prefs.confirm_remote_power_when_active,
            )
        };
        let allow_owner_control = state
            .host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow_owner_control;
        let allow_now = allow_remote_power && allow_owner_control;

        let mut all_effects: Vec<CoordinatorEffect> = Vec::new();

        // 1) 消费后台电源执行线程结果
        let finished: Vec<(String, Result<(), String>)> = self
            .exec_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for (req_id, res) in finished {
            match res {
                Ok(()) => self.coordinator.mark_execution_dispatched(&req_id),
                Err(err) => {
                    eprintln!("[rc-ui] 独立模式执行远程电源操作失败 (req={req_id}): {err}");
                    all_effects.extend(self.coordinator.mark_execution_failed(&req_id, &err));
                }
            }
        }

        // 2) 消费本地倒计时确认窗回调
        let decisions: Vec<PowerPromptDecision> = self
            .prompt_decisions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for dec in decisions {
            match dec {
                PowerPromptDecision::ConfirmNow { request_id } => {
                    all_effects
                        .extend(self.coordinator.confirm_now_by_host(&request_id, allow_now));
                }
                PowerPromptDecision::Cancel { request_id } => {
                    all_effects.extend(self.coordinator.cancel_by_host(&request_id));
                }
            }
        }

        // 3) 消费入站 power_action 与 power_action_cancel
        let local_did = sig.status().device_id.unwrap_or_default();
        while let Some(ev) = sig.try_recv_power_action() {
            let Some(action) = PowerActionKind::parse(&ev.action) else {
                let _ = sig.send_power_action_ack(
                    &ev.request_id,
                    &local_did,
                    false,
                    "rejected",
                    0,
                    Some("invalid_input"),
                    "不支持的电源操作类型",
                );
                continue;
            };
            let policy = HostPowerPolicyContext {
                allow_remote_power: allow_now,
                confirm_remote_power_when_active: confirm_when_active,
                is_locked_or_prelogin: rc_ui::platform::is_screen_locked(),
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
            all_effects.extend(self.coordinator.on_incoming_request(req, &policy, now));
        }

        while let Some(cancel) = sig.try_recv_power_action_cancel() {
            all_effects.extend(self.coordinator.cancel_by_controller(&cancel.request_id));
        }

        // 4) 推进倒计时状态机
        let phase_before = self.coordinator.phase(now);
        let tick_effs = self.coordinator.tick(now, allow_now);
        if !allow_now
            && tick_effs.is_empty()
            && !matches!(phase_before, HostPowerPhase::Idle)
            && matches!(self.coordinator.phase(now), HostPowerPhase::Idle)
        {
            eprintln!(
                "[rc-ui] 独立模式快路径远程电源宽限期内开关已关闭，已本地中止 ({phase_before:?})"
            );
        }
        all_effects.extend(tick_effs);

        // 5) 执行副作用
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
                        &local_did,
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
                        &local_did,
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
                    let decisions_q = Arc::clone(&self.prompt_decisions);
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
                    let retired_host = {
                        let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
                        host.handle.take()
                    };
                    let bye_reason = match action {
                        PowerActionKind::Reboot => ByeReason::SessionSwitching,
                        PowerActionKind::Shutdown => ByeReason::Normal,
                    };
                    let outcomes = Arc::clone(&self.exec_outcomes);
                    let req_for_err = request_id.clone();
                    let outcomes_for_err = Arc::clone(&self.exec_outcomes);
                    if let Err(err) = std::thread::Builder::new()
                        .name("rc-ui-power-exec".to_string())
                        .spawn(move || {
                            if let Some(mut h) = retired_host {
                                h.stop_with_reason(bye_reason);
                            }
                            std::thread::sleep(Duration::from_millis(120));
                            let res = rc_ui::platform::execute_power_action(action, force);
                            outcomes
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push_back((request_id, res));
                        })
                    {
                        outcomes_for_err
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push_back((
                                req_for_err,
                                Err(format!("启动远程电源执行线程失败：{err}")),
                            ));
                    }
                }
            }
        }
    }
}

/// 计算独立模式下向信令服务端宣告的 `power_control_capable` 状态。
#[must_use]
pub(crate) fn compute_standalone_power_capable(state: &AppState) -> bool {
    let allow_remote_power = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow_remote_power;
    let allow_owner_control = state
        .host
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow_owner_control;
    allow_remote_power
        && allow_owner_control
        && matches!(
            rc_ui::platform::power_action_capability(),
            PowerActionCapability::Supported
        )
}
