//! `rc-host-agent` 主循环非阻塞事件泵、状态快照与菜单栏展示构建。
//!
//! 本模块中全部方法均在 `< 1ms` 内存上下文内完成，严禁调用 `HostHandle::spawn*`、
//! `HostHandle::stop*` 或同步磁盘读写，确保 AppKit 主线程与 IPC 永不卡顿。

use std::sync::Arc;
use std::time::Instant;

use rc_ui::auth_client::AuthSessionManager;
use rc_ui::host_bridge::HostUpdate;
use rc_ui::metal_attach::{self, StatusBarDisplay};
use rc_ui::server_config::ServerConnectionState;
use rc_ui::service_ipc::{
    ActiveControllerEntry, AgentSnapshot, DeviceControlStateEvent, ServiceSessionType,
};
use rc_ui::signal_client::{DeviceStatusEvent, DeviceWolCapabilityEvent};

use crate::agent_state::{
    normalize_device_id_digits, AgentInner, PumpOutcome, CERT_SYNC_CHECK_INTERVAL,
    HOST_RETRY_INTERVAL, MAX_PENDING_DEVICE_EVENTS, OFFLINE_DISK_CHECK_INTERVAL,
};
use crate::ipc_and_signal::RetiredHandles;

impl AgentInner {
    pub(crate) fn snapshot(&self) -> AgentSnapshot {
        AgentSnapshot {
            enabled: self.host.is_some() && self.effective_allow_remote_assist(),
            allow_assist_file_transfer: self.prefs.allow_assist_file_transfer,
            host_running: self.host.is_some(),
            listen_addr: self.listen_addr.clone(),
            display_addr: self.display_addr.clone(),
            password: self.password.clone(),
            custom_password: self.custom_password,
            backend: self.backend.clone(),
            connected_peer: self.connected_peer.clone(),
            pending_approval: self.pending_approval.clone(),
            device_id: self.device_id.clone(),
            signal_online: self.signal_online,
            session_type: self.session_type,
            degraded_permissions: self.degraded_permissions,
            permissions: self.permissions.clone(),
            upnp_status: self.signal.as_ref().map(|s| s.upnp_status()),
            active_controllers: self
                .host
                .as_ref()
                .map(|h| h.active_controllers())
                .unwrap_or_else(|| self.active_controllers.clone()),
        }
    }

    pub(crate) fn status_bar_display(&self) -> StatusBarDisplay {
        let session_label = match self.session_type {
            ServiceSessionType::LoginWindow => "登录界面托管".to_string(),
            ServiceSessionType::Aqua => "后台服务运行中".to_string(),
            ServiceSessionType::Standalone => "独立后台模式".to_string(),
        };
        let list = self
            .host
            .as_ref()
            .map(|h| h.active_controllers())
            .unwrap_or_else(|| self.active_controllers.clone());
        let active_controllers = list
            .iter()
            .map(metal_attach::format_controller_menu_label)
            .collect::<Vec<_>>();
        StatusBarDisplay {
            device_id: self.device_id.clone(),
            signal_online: self.signal_online,
            connected_peer: self.connected_peer.clone(),
            active_controllers,
            missing_permissions: self.degraded_permissions
                || (self.permissions.platform_supported && !self.permissions.host_ready),
            session_label,
        }
    }

    pub(crate) fn apply_device_status_event(&mut self, ev: &DeviceStatusEvent) -> bool {
        let Some(ref local_did) = self.device_id else {
            return false;
        };
        let norm_local = normalize_device_id_digits(local_did);
        let norm_ev = normalize_device_id_digits(&ev.device_id);
        if norm_local.is_empty() || norm_local != norm_ev {
            return false;
        }
        let changed = self.allow_owner_control != ev.allow_remote_control;
        if changed {
            self.allow_owner_control = ev.allow_remote_control;
            self.bump_state_epoch();
            if let Some(ref host) = self.host {
                host.set_allow_owner_control(ev.allow_remote_control);
            }
            self.sync_signal_power_capable();
        }
        changed
    }

    pub(crate) fn enqueue_device_status_event(&mut self, ev: DeviceStatusEvent) {
        if self.pending_device_events.len() >= MAX_PENDING_DEVICE_EVENTS {
            self.pending_device_events.pop_front();
        }
        self.pending_device_events.push_back(ev);
    }

    pub(crate) fn enqueue_device_wol_event(&mut self, ev: DeviceWolCapabilityEvent) {
        if self.pending_device_wol_events.len() >= MAX_PENDING_DEVICE_EVENTS {
            self.pending_device_wol_events.pop_front();
        }
        self.pending_device_wol_events.push_back(ev);
    }

    pub(crate) fn enqueue_control_state_event(&mut self, ev: DeviceControlStateEvent) {
        if self.pending_control_state_events.len() >= MAX_PENDING_DEVICE_EVENTS {
            self.pending_control_state_events.pop_front();
        }
        self.pending_control_state_events.push_back(ev);
    }

    /// 主循环非阻塞事件泵（永远 `< 1ms`：严禁在此处调用 `HostHandle::spawn*`、`HostHandle::stop*` 或同步读盘）。
    pub(crate) fn pump_events(&mut self, now: Instant, stopping: bool) -> PumpOutcome {
        self.prune_expired_p2p_port_leases(now);
        let mut changed = std::mem::take(&mut self.tray_dirty);
        let mut retired = RetiredHandles::default();
        let mut revoked_reason: Option<String> = None;
        let mut pending_power_commit = None;

        if let Some(sig) = self.signal.clone() {
            while let Some(raw_reason) = sig.try_recv_kicked_reason() {
                if let Some(zh) = rc_ui::signal_client::classify_auth_revocation_kick(&raw_reason) {
                    revoked_reason = Some(zh);
                    break;
                }
            }

            while let Some(status) = sig.try_recv_status() {
                if revoked_reason.is_some() {
                    break;
                }
                let next_online = status.state == ServerConnectionState::Connected;
                if next_online != self.signal_online {
                    self.signal_online = next_online;
                    changed = true;
                }
                if let Some(did) = status.device_id {
                    if self.device_id.as_deref() != Some(did.as_str()) {
                        self.device_id = Some(did.clone());
                        self.bump_state_epoch();
                        if let Some(ref lan) = self.lan {
                            lan.set_local_device_id(Some(did));
                        }
                        changed = true;
                        if self.host.is_some() {
                            self.sync_running_host_runtime_fields();
                        } else {
                            self.sync_signal_allow_assist();
                        }
                    }
                }
            }

            while let Some(dev_ev) = sig.try_recv_device_status() {
                if revoked_reason.is_some() {
                    break;
                }
                if self.apply_device_status_event(&dev_ev) {
                    changed = true;
                }
                self.enqueue_device_status_event(dev_ev);
            }

            while let Some(wol_ev) = sig.try_recv_device_wol_status() {
                if revoked_reason.is_some() {
                    break;
                }
                self.enqueue_device_wol_event(wol_ev);
            }

            if revoked_reason.is_none() {
                for (device_id, active_controllers) in sig.drain_control_state_events() {
                    self.enqueue_control_state_event(DeviceControlStateEvent {
                        device_id,
                        active_controllers: active_controllers
                            .into_iter()
                            .map(ActiveControllerEntry::from)
                            .collect(),
                    });
                }
            }

            // 懒加载 reject_mtls：仅在确实收到需要拒绝的入站中继请求时构造，避免 host 缺位时 20 次/秒空转读盘解析私钥。
            let mut reject_mtls: Option<Option<rc_ui::relay_transport::RelayMtlsConfig>> = None;
            while let Some(incoming) = sig.try_recv_incoming() {
                if revoked_reason.is_none() {
                    if let Some(ref host) = self.host {
                        host.offer_relay_incoming(incoming);
                        continue;
                    }
                }
                let mtls = reject_mtls.get_or_insert_with(|| {
                    self.build_mtls_bundle()
                        .map(|b| b.to_relay_mtls_config(None))
                });
                rc_ui::relay_transport::reject_relay_incoming_fast(incoming, mtls.clone());
            }

            if revoked_reason.is_none() {
                if let Some(commit) = self.pump_power_events(&sig, now, false) {
                    pending_power_commit = Some(commit);
                }
            } else {
                // 账号被强制下线：立即丢弃入站队列并重置协调器、关闭本地倒计时窗，防止继续执行或卡死 Committing。
                while sig.try_recv_device_power_status().is_some() {}
                while sig.try_recv_power_action_status().is_some() {}
                while sig.try_recv_power_action().is_some() {}
                while sig.try_recv_power_action_cancel().is_some() {}
                self.power.reset_and_dismiss();
            }
        }

        let mut revoked_wipe: Option<(Arc<AuthSessionManager>, u64, String)> = None;
        if let Some(reason) = revoked_reason {
            eprintln!("[rc-host-agent] 收到服务端强制下线通知 ({reason})，立即清空内存会话并异步擦除磁盘凭据");
            self.auth_epoch = self.auth_epoch.wrapping_add(1);
            self.bump_state_epoch();
            self.last_offline_disk_check = now;
            self.cancel_active_spawn();
            // 仅在内存原子替换为空 AuthSessionManager（零文件锁/磁盘 I/O，绝不阻塞 AppKit 主线程）；
            // 磁盘 auth.json / 证书清理与 rc-daemon 通知交由后台线程在 config_io_lock 下按 auth_epoch 安全执行。
            let old_auth = self.current_auth();
            let empty_auth = Arc::new(AuthSessionManager::new(
                self.server_cfg.clone(),
                old_auth.auth_path(),
                old_auth.cert_manager(),
            ));
            self.replace_auth(empty_auth);
            revoked_wipe = Some((old_auth, self.auth_epoch, self.ipc_secret.clone()));
        }

        if !self.is_authenticated()
            && (self.host.is_some() || self.signal.is_some() || self.lan.is_some())
        {
            self.cancel_active_spawn();
            let mut retired_all = self.take_all_handles();
            retired_all.hosts.extend(retired.hosts);
            self.signal_online = false;
            self.device_id = None;
            self.allow_owner_control = true;
            self.pending_device_events.clear();
            self.pending_device_wol_events.clear();
            self.pending_control_state_events.clear();
            self.power.reset_and_dismiss();
            self.clear_host_runtime_fields("", false);
            return PumpOutcome {
                tray_changed: true,
                retired: retired_all,
                schedule_host_retry: false,
                schedule_offline_auth_check: None,
                schedule_cert_sync_check: None,
                revoked_wipe,
                pending_power_commit: None,
            };
        }

        let schedule_offline_auth_check = if !stopping
            && !self.is_authenticated()
            && self.server_cfg.is_configured()
            && self.host.is_none()
            && self.signal.is_none()
            && self.lan.is_none()
            && now.saturating_duration_since(self.last_offline_disk_check)
                >= OFFLINE_DISK_CHECK_INTERVAL
        {
            self.last_offline_disk_check = now;
            Some(self.auth_epoch)
        } else {
            None
        };

        let allow_assist = self.effective_allow_remote_assist();
        let mut host_stopped = false;
        let mut lan_dirty = false;
        if let Some(ref host) = self.host {
            while let Some(upd) = host.try_recv_update() {
                changed = true;
                match upd {
                    HostUpdate::Listening {
                        listen_addr,
                        display_addr,
                        backend,
                    } => {
                        self.listen_addr = Some(listen_addr);
                        self.display_addr = Some(display_addr);
                        self.backend = backend;
                        self.active_controllers.clear();
                        lan_dirty = true;
                    }
                    HostUpdate::ApprovalRequested(prompt) => {
                        if !allow_assist {
                            let _ = host.respond_approval(prompt.generation, false);
                        } else {
                            self.pending_approval = Some(prompt);
                        }
                    }
                    HostUpdate::ApprovalCancelled { generation } => {
                        if self
                            .pending_approval
                            .as_ref()
                            .is_some_and(|p| p.generation == generation)
                        {
                            self.pending_approval = None;
                        }
                    }
                    HostUpdate::ClientConnected { remote_addr } => {
                        self.pending_approval = None;
                        self.connected_peer = Some(remote_addr);
                    }
                    HostUpdate::OwnerConnected {
                        caller_device_id, ..
                    } => {
                        self.pending_approval = None;
                        self.connected_peer = Some(format!("自控设备 {caller_device_id}"));
                    }
                    HostUpdate::ClientDisconnected { .. } => {
                        self.connected_peer = None;
                    }
                    HostUpdate::PasswordRotated { password } => {
                        if !self.custom_password {
                            self.password = password;
                        }
                    }
                    HostUpdate::ActiveControllersChanged { controllers } => {
                        self.active_controllers = controllers;
                    }
                    HostUpdate::Stopped => {
                        self.clear_host_runtime_fields("", self.degraded_permissions);
                        host_stopped = true;
                        lan_dirty = true;
                        break;
                    }
                    HostUpdate::Error { message, ui_error } => {
                        if let Some(ref ui) = ui_error {
                            eprintln!(
                                "[rc-host-agent] 被控端运行异常 [{}] {}: {}",
                                ui.code, ui.title, message
                            );
                        } else {
                            eprintln!("[rc-host-agent] 被控端运行异常: {message}");
                        }
                    }
                }
            }
        }
        if host_stopped {
            retired.push_host(self.host.take());
            self.sync_signal_allow_assist();
        }
        if lan_dirty {
            self.sync_lan_advertising();
        }

        // 低频 5s 自动重试恢复：覆盖绑定失败、HostUpdate::Stopped 以及权限降级静默恢复，
        // 统一写入 last_host_retry_at 杜绝 20Hz 自旋与连续崩溃紧循环。
        let schedule_host_retry = if !stopping
            && self.host.is_none()
            && self.is_authenticated()
            && self
                .last_host_retry_at
                .is_none_or(|t| now.saturating_duration_since(t) >= HOST_RETRY_INTERVAL)
        {
            self.last_host_retry_at = Some(now);
            true
        } else {
            false
        };

        let schedule_cert_sync_check = if !stopping
            && self.is_authenticated()
            && self.host.is_some()
            && now.saturating_duration_since(self.last_cert_sync_check) >= CERT_SYNC_CHECK_INTERVAL
        {
            self.last_cert_sync_check = now;
            Some(self.auth_epoch)
        } else {
            None
        };

        PumpOutcome {
            tray_changed: changed,
            retired,
            schedule_host_retry,
            schedule_offline_auth_check,
            schedule_cert_sync_check,
            revoked_wipe,
            pending_power_commit,
        }
    }
}
